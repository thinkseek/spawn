#!/bin/sh
# The gate: one black-box judge for every landing, RSI or fleet
# (docs/fleet-architecture.md §10.2).
#
# usage: gate.sh <bare-repo> <base-commit> <candidate-commit> <scenarios-dir> [<scenario>]
#        gate.sh --base-only <bare-repo> <base-commit> <scenarios-dir>
#        gate.sh --base-keys <bare-repo> <base-commit> <scenarios-dir>
#
# Exports both commits to temporary directories and judges the candidate
# with the controller's scenarios, never the trees' own: a candidate cannot
# weaken the test that judges it.
#
# - The candidate may not change a path listed in `<scenarios-dir>/protected`
#   (one prefix per line, `#` comments, `!<prefix>` for an exception): the
#   controller's tasks, scenarios, gate and black-box tests, and the UI's
#   build configuration (all of `web/` but `web/src/` and `web/index.html`). Paths are compared as git stores them (no
#   rename detection, no quoting); a path with a newline is refused, and so
#   is every candidate when the list is missing (an empty list protects
#   nothing on purpose).
# - It may not change anything under a `node_modules/` or `target/`
#   directory.
# - It may not add build-time code: a changed `build.rs` or `.cargo/`, a
#   `build =` key in any Cargo.toml of the tree (cargo would run the file it
#   names as a build script), a workspace member with a build script or a
#   proc-macro target, or a local crate outside the workspace with either
#   that is new or whose directory the diff touches.
# - `<scenarios-dir>/build`, when present, builds each tree (run inside it).
# - With a task scenario: it must fail on the base (exit exactly 1) and pass
#   on the candidate, 3 runs of 3 (P25: once landed it is every later gate's
#   regression); a pass and then a failure rejects the candidate.
# - Every other scenario in the directory must pass on the candidate, except
#   ratchet scenarios (a line `# rsi: ratchet`), which compare against the
#   base and so fail on any tree that did not improve, task-only scenarios
#   (a line `# rsi: task-only`), which a gate cannot judge and which are run
#   only as their own task's scenario, never on the base for another gate
#   nor as a regression (029: the sandbox has no systemd user manager), and objective
#   scenarios (`<digits>.sh`) the base fails too: an objective nobody has
#   solved yet is not a regression, and must not block unrelated work. One
#   the base fails that was solved, with all else that decides it the same, on an ancestor of
#   the base is not an objective nobody solved: main is red on it, said
#   ("main red: <name>") and listed in the verdict (`main_red_scenarios`),
#   and still no verdict on the candidate ("Main red on a scenario" below).
#   One the base solved that fails on the candidate is run again and
#   compared with the base, run now ("Three classes of a failing
#   regression" below): rejected only as a candidate failure. One on the
#   owner's `quarantined` list is not run at all, and named.
#   `check-*` scenarios are invariants and always must pass. A check that
#   fails on the candidate is run again there; one that fails twice is run
#   on the base: passing there, it is a regression (rejected); failing there
#   too, it is no verdict on the candidate, and is run on the base once
#   more: two base runs that exit 1 with the same failing tests (the
#   `FAILED <test>:` lines check-tests.sh prints) say main is red on the
#   check (main_red: exit 6 with `on` `main` and the failures); anything
#   else is a host or harness fault (exit 6, `on` `candidate and base`,
#   below). One that passes the second time is
#   a flake, said in the log, and the gate goes on ("Checks run twice"
#   below).
#
# A scenario that cannot be judged here. Some objectives judge the host
# itself (029: every execution and gate in a systemd user scope with memory
# and CPU limits), and the gate's sandbox has no systemd user manager and no
# delegated cgroup (the owner's ruling, 2026-11-06). Such a scenario exits 6
# and says why (029's "cannot be judged here: ..."). Exit 6 from the
# scenario is not the harness error above: it says the host cannot judge that
# scenario at all, the same on every run, and the gate reads it as a fact
# about the host, never as a result:
# - on the base, the result is `cannot_judge`, recorded in the base cache
#   like solved and unsolved (one run: the host says the same every time); a
#   gate on a tree for another objective is therefore not stopped by it (an
#   unmarked scenario that does this; 029 itself is task-only, above, and so
#   never in another gate's set);
# - on the candidate, a regression whose scenario exits 6 is skipped
#   ("| <name> cannot be judged here: not a regression"), and a *task*
#   scenario that exits 6 makes the gate write {"cannot_judge":true,
#   "scenario":"<name>"} to SPAWN_GATE_VERDICT and exit 6: no verdict. The
#   integrator records `host_fault` with the evidence `cannot_judge` (beside
#   the gate's own `host_fault` fact), retried after the backoff and counted
#   toward no halt: nothing is rejected or aborted. Which objectives the
#   gate cannot judge: deploy/systemd/README.md "Which objectives the gate
#   cannot judge" lists them, 029 and why.
# - one fact of the kind is the gate's own, not a scenario's: a base whose
#   dependency graph does not resolve offline (the static checks, "the
#   whole dependency graph"): the same fact with the scenario
#   `dependencies`, any objective's; the candidate is never rejected for a
#   graph its base cannot resolve here either.
# - and one is asked before anything runs: a prerequisite a scenario or check
#   declares (`# needs: ...`) that the sandbox does not show ("Preflight"
#   below): the same fact, with the scenario that declared it and the
#   `prerequisite` it lacks.
#
# Preflight. A scenario or check says what it needs of the host on lines
# `# needs: <prerequisite> ...`, which the gate reads without running it:
# `controller:<path>` (a path under the controller's checkout, a trailing
# `/` for a directory), `tool:<name>` (a program on PATH) or an absolute
# path. The gate asks for all of them in one sandbox, the view every
# scenario gets, after the static checks and before the base's build or any
# scenario: one that is missing ends the gate at once, exit 6 with
# {"cannot_judge":true,"scenario":"<name>","prerequisite":"<what>"}, where
# the scenario itself would have failed for it only when its turn came (an
# owner gate, 2026-11-10: check-web.sh found no node_modules in 11 ms, 55
# minutes in). Only what the host owes the scenario is declared: a file the
# tree under test may lack is that tree's result, never a prerequisite
# (036's dispatcher files: a tree without them is unsolved).
#
# Exit-code contract for objective scenarios and the task scenario: 0 =
# pass, 1 = an assertion failed, 6 = the host cannot judge it here (below: "A
# scenario that cannot be judged here"), anything else = a harness error (a
# missing tool, an unreachable database, a timeout kill). Each is judged on
# the base BEFORE any candidate code runs, since both share the test server
# and a candidate could otherwise sabotage the base's run (the one base run
# that comes later, of a regression that failed, accepts nothing for a
# task's candidate: "Three classes of a failing regression"): 0 = solved, 1
# (twice, from two runs that agree) = unsolved, 6 = cannot_judge (cached: the
# host's answer does not change), anything else is a host fault (exit 6 with
# its fact in the verdict file, no verdict: the integrator records
# `host_fault`, retried after a backoff and counted toward no halt, never a
# skip). The one other shape is objective 033's: a first run that exits 1
# and a second that exits 0 (a base that disagrees with itself) keeps the
# gate's own pair of lines and exit 4, which the integrator records as
# `base_disagrees`, also a host fault counted toward no halt; the pair and
# exit 4 are 033's statement of it, one run is one record, never the host
# fact too. Apart from that pair, exit 4 is left for a run the gate itself
# lost (ended without a result). The base's
# runs all end before the candidate builds; within each phase, scenarios run
# SPAWN_GATE_JOBS at a time, the log and the verdict still the serial
# order's ("Parallel runs" below). Results are
# cached in ${XDG_CACHE_HOME:-~/.cache}/spawn/gate-base, keyed by everything
# that decides them (the base commit, the scenario's blob, this file's, the
# toolchain, and the files the scenario names: "The base cache" below),
# written outside the sandbox and hidden from it (a tmpfs over it, and the
# gate refuses to run when the directory lies under anything the sandbox
# binds back); the base moves only on landings, so most runs build and run
# nothing on the base. The base is built only on a cache miss.
#
# The cache's limit is the same-uid limit: candidate code in the sandbox
# can neither see nor write it, but any process outside the sandbox that
# runs as this uid can (on a host without containers, every agent). One that
# writes "unsolved" for an objective under the current key lets a candidate
# that breaks that objective land. Closing that needs the gate under a uid
# agents do not have.
#
# Task-scenario candidate harness codes (issue #475 evaluation). The task
# scenario is the one acceptance test for the task itself: its base phase
# must settle `1,1` (the designed assertion failure, twice) before any
# candidate code runs, so a base run exiting 2/127 or anything else is
# already a `host_fault` exit 6 (the base task block in `base_job` and
# `verify_task_base` in the standalone spawn-gate runner), never a
# candidate verdict. On the candidate the task must pass 3 of 3. Unlike an
# objective/check regression, where an exit 2 or more is the harness's own
# vote and routes to `cannot_judge` ("harness on the candidate", below), a
# task candidate run that exits 2/127 on its first attempt — or a later run
# after a pass — stays a candidate rejection: the acceptance run did not
# produce the required three passes, and the controller-owned scenario and
# the host harness already proved healthy on the base. The raw code is
# preserved in the job's stage line and `$job/runs` (and in the Rust
# runner's reason), so a 2/127 rejection is diagnosable as
# environment-shaped; the pinned verdict reason stays "scenario fails on
# the candidate" (or the 3-of-3 unstable phrase), because spawn-cli and
# `scripts/rsi/test-gate.sh` exact-match it. A dedicated exit convention
# beyond `cannot_judge` exit 6 was evaluated and deliberately not
# introduced here: it would change the integrator's retry/halting contract
# and the release-pinned spawn-gate parity for a class the base `1,1`
# already bounds. The cross-repo hardening (strict `no-room` shape
# validation, classifier CR/space-tab field parity, cache-key hex and
# newline validation) lands in thinkseek/spawn-gate and reaches this gate
# only through a new pinned release (ADR-011 release-only decoupling).
#
# Three classes of a failing regression (the owner, 2026-11-10: "a clear
# separation between candidate failures, test defects, and infrastructure
# failures. A broken validator should not automatically reject valid
# product work"; an owner gate had run 39 minutes and rejected valid work
# on 028, whose timing check failed on main itself at that load, against a
# base result cached from a quiet host hours earlier). One failing run of a
# numbered scenario the base solved used to be the rejection. Now such a
# run is judged as a failing check is ("Checks run twice" below), in its
# own slot and only when it fails, so a gate in which nothing fails pays
# nothing:
# - it runs again on the candidate;
# - then on the base, now, in this gate (never the cached result, which
#   says what the base did on the host as it was then), up to twice: a run
#   that exits 1 settles that the base fails it too, a second run follows a
#   pass;
# - failing twice on the candidate and passing twice on the base: a
#   candidate failure, rejected with the reason it always had;
# - failing once and then passing on the candidate, the base passing twice:
#   a third run on the candidate. Two failures of three: a candidate
#   failure, rejected. One of three: unstable on the candidate, which is
#   neither a pass nor a failure: the gate states `cannot_judge` for the
#   scenario (exit 6, its `reason` "unstable on the candidate: ..."),
#   judged again after the integrator's backoff. Never accepted on it: a
#   candidate that brought a race in would slip through;
# - only an exit 1 is a failure's vote: the scenario's own verdict that a
#   check failed. An exit 2 or more is the harness saying it could not
#   judge (056 in judging 01a1cc27de: 2, then 0, then 2, was rejected as a
#   candidate failure). Two exit 1s are a candidate failure as above, and
#   so is one exit 1 with no pass beside it (1, then 2; 2, then 1: a
#   candidate that fouls its own test server makes the next run exit 2);
#   one exit 1 among passes is unstable; any other mix with a failure (2,
#   then 2; 2, then 0, then 2; 1, then 0, then 2; 2, then 0, then 0) is
#   `cannot_judge`,
#   "harness on the candidate: ...", judged again after the backoff and,
#   like unstable, never accepted on it;
# - Like for like before a rejection (design-gate-like-for-like.md; 099 on
#   322: 1, then 1 at 4 at a time, the base 0, then 0 alone, a wrong
#   rejection a repeat gate accepted). The candidate's runs ran beside the
#   gate's other jobs on the candidate phase's server; the base's ran alone
#   on a fresh one. So when two exit 1s would reject (1, then 1; 1, then 0,
#   then 1) and they ran at load (SPAWN_GATE_JOBS above 1, the scenario not
#   on the serial list), the candidate runs it once more as the base did:
#   alone, on a fresh test server of its own (with the gate's own server,
#   SPAWN_GATE_PG_*; without one, on the shared server, as the base's runs
#   then are), in a fresh sandbox, its stage
#   line "... must still pass (alone)". An exit 1 alone: the candidate
#   failure stands. An exit 0 alone: `cannot_judge`, "load-sensitive on the
#   candidate: fails at <n> at a time (...), passes alone (0) as the base
#   does (...): no verdict", the fact's `load_sensitive` naming the
#   scenario, its runs and times; never accepted on it, since nothing here
#   shows the base under that load, and a race the candidate brought in
#   looks the same. Unless it was slower alone than the slower base run by
#   both twice and 15 s (SPAWN_GATE_SOLO_SLOW_MS, the suite's seam): a
#   candidate failure, "slower alone than the base (...)". An exit 2 or more
#   alone: `cannot_judge`, "harness on the candidate (solo): ...". One exit 1
#   with no pass (1, then 2) gets no run alone: a candidate that fouls its
#   own server is shown by that server, which a fresh one would hide;
# - the base failing a run (exit 1): a validator defect. The scenario fails
#   on the base too, under the same conditions, so it is no evidence
#   against the candidate, and never a rejection. What it is instead
#   depends on whose candidate it is, because this base run comes after
#   candidate code ran, on the test server both share and beside the
#   candidate's other runs: a candidate that breaks the scenario and can
#   make the base's late run fail as well (by what it leaves on the server,
#   or by the load of its own binary in the runs next door: 028 is
#   load-sensitive) would turn its own regression into a validator's
#   defect. So, as for a check, a late base run may spare a task's
#   candidate a rejection and may never accept it: the gate ends with the
#   fact (exit 6, `host_fault`, `on` `candidate and base`, `evidence`
#   `validator_defect`, `validator_defects` naming the scenario), judged
#   again after the backoff. For the owner's own candidate
#   (SPAWN_GATE_OWNER_CANDIDATE=1, the integrator's to set for an owner's
#   push: the owner does not sabotage the owner's gate) the gate goes on,
#   judges every other scenario, and its verdict names the defective
#   validators (`"validator_defects":["028.sh"]`): accepted, if nothing
#   else rejects;
# - a base run that exits neither 0 nor 1, or a base that cannot be built:
#   infrastructure, no verdict (exit 6, `host_fault`, `on` `candidate and
#   base`), as for a check.
# The log says the class in these words: "candidate failure", "validator
# defect (fails on the base too, under the same conditions)",
# "infrastructure (cannot judge)". The task's own scenario keeps its rules
# (it must fail on the base and pass on the candidate), and a scenario the
# base did not solve is no regression, as before.
#
# The base's run after the candidate's is kept apart from what the
# candidate touched (the owner, 2026-11-10: "base and candidate tests
# should have isolated state to prevent cross-contamination"). It starts
# once the scenario's candidate runs have ended, their sandboxes and every
# process in them gone; with nothing else of this gate beside it (it asks
# run_jobs to be alone, as a scenario on the serial list is, so the
# candidate's other runs are not its load); in a sandbox of its own, like
# every run (a fresh /tmp, an empty $HOME); on the base's tree, which a
# candidate's run sees read-only; and on a test server no candidate run
# used: a second server of the gate's own, started for these runs from the
# gate's copy of the template, as the candidate phase's was, and stopped
# after them. A gate on a shared server (SPAWN_TEST_DATABASE_URL and no
# server of its own) cannot have that last part, so there a base that
# fails after the candidate ran is evidence of nothing: infrastructure, no
# verdict, for the owner's candidate too, and the log says why. The
# isolation is defence in depth: it does not change who may be accepted on
# a late base run.
#
# A validator the owner knows is broken: `<scenarios-dir>/quarantined`, a
# list like `serial` (a file name a line, `#` for a comment). A scenario on
# it is not run as a regression, nor judged on the base for one; the log
# and the verdict name it in every gate (`"quarantined":["028.sh"]`), so it
# cannot be forgotten there. Without the list a validator defect would give
# every task's candidate no verdict for as long as the validator stays
# broken. The price: while a scenario is listed, nothing catches a candidate
# that breaks it, and unlisting it may find main red. The task's own
# scenario is never skipped by it. The list is the
# controller's, and the tree's copy lies under the protected paths, so only
# an owner's push changes it. It is in no base cache key: it decides which
# scenarios run, never what one of them says.
#
# A known failure first (the owner, 2026-11-10: "Don't repeat expensive
# gates when the same unresolved failure is likely to occur"; the gate
# above took 39 minutes to say what the gate before it had said). The
# regression whose failure last ended a gate of these scenarios, as a
# candidate failure, a validator defect or unstable, is on record beside
# the base cache (`gate-solved/<root commit>/.known-failure.<a hash of the
# scenarios' names>`: written by the gate alone, and under the tmpfs that
# hides the solved index from the sandbox). The next gate judges it first:
# it is the first of the candidate's jobs, started before the serial list
# and alone, as a scenario on that list is, and its block is the first
# printed. Alone, because a regression that fails waits for the gate's
# other runs to end before the base's run of it ("Three classes of a
# failing regression"): with none started, a failure that is still there
# is found in that scenario's own runs and, as a candidate failure, ends
# the gate at once; a gate it passes in has run one scenario by itself.
# The one thing that changes is
# which failure is named when two scenarios fail: the known one, not the
# first in the scenario order. A run of it that passes removes the record,
# and the order is the scenario order again. A gate in which nothing ever
# failed has no record.
#
# What is never cached (GitHub issue #29). The exit code is the whole
# contract: an entry is written for exit 0, for exit 1 twice and for exit
# 6, and for nothing else. A run that could not judge (the server it
# started gave no answer, a connection closed under it, a tool or a
# database missing, a kill) is a harness error, any other code: on the base
# it writes no entry and ends the gate with its fact (`host_fault`), so the
# next gate judges the objective again. Exit 1 is therefore the scenario's
# statement that it asserted and the tree failed, and a scenario must keep
# it for that. One that exits 1 for a transport error has said "unsolved",
# and two such runs are an entry every later gate on that base believes:
# the objective is no regression for any of them, unguarded until main
# moves (Supply PA's 015, 043 and 057, 2026-11-09: "fetch failed: other
# side closed", a keep-alive race, which the drivers' harness reported as
# a failed assertion; a candidate that broke 057 was accepted). The gate
# does not guess it from what a run prints: the words are the tree's to
# print too, a tree whose server closes its connections is a tree that
# fails, and a pattern loose enough to catch the next transport error would
# take a real failure for one and judge nothing. What tells them apart is
# known where the request is made, so the scenario's harness says it, by
# its exit code. Nor is a run the gate itself lost an exit 1: one that left
# no status (its subshell killed before it wrote one, its job's directory
# gone) used to read as 1, and twice as `unsolved`; job_run returns 4 for
# it and says so in the run's block.
#
# Results reused from the base (GitHub issue #48). A candidate that changes
# no crate builds the base's `spawn` again, byte for byte, and a scenario
# that only drives that binary then says on the candidate what it said on
# the base. Such a regression is not run: the base's `solved` is the
# candidate's, said in the log per scenario with the reason, and named in
# the verdict (`"reused":["007.sh",...]`), so a verdict still says which
# results were runs. Only when all of this holds ("reuse_plan" below), and
# anything else is a run:
# - the scenario opts in: a line `# reads: binary [<path> ...]` says what a
#   run of it reads of the tree under test, all of it: `binary` (SPAWN_BIN)
#   and paths inside the tree. One that declares nothing is never reused;
# - the candidate's `spawn` (target/gate/spawn, hashed as the build hook
#   left it, before anything else ran in the tree) has the sha256 of the
#   binary the base's result was taken on. That hash is in the base cache
#   entry (`binary <sha256>`, written with the result by the run that
#   earned it), so a base phase read whole from the cache still knows it;
#   an entry without one is never reused from;
# - the base's result is `solved`, by a run in this gate or an entry a run
#   wrote (a base run, or a candidate run's seed); a reused result seeds
#   nothing, so no result is ever two reuses away from a run;
# - every path it declares is the same in both commits and in both
#   exported trees, and the tree's own copy of the scenario is the same in
#   both commits (the run would use the controller's, as always: a
#   candidate that edits a scenario is run on it all the same);
# - it is not on the `serial` list (a load-sensitive result is that run's
#   own), not the task's scenario, not a check, and neither it nor a file
#   it names reads SPAWN_BASELINE_TREE, runs cargo or reads target/, by
#   that name or as CARGO_TARGET_DIR or the directory of SPAWN_BIN.
# SPAWN_GATE_REUSE=0 turns it off: every regression is run.
#
# The regressions that passed (objective 056). A verdict names the
# regressions this gate ran on the candidate whose run passed, checks
# among them (`"passed":["003.sh","check-tests.sh",...]`, in the log's
# order); those taken from the base are `reused`, as above, never both.
# The task's own scenario is not in it: it is the verdict itself. A check
# that failed once and passed again is in `passed` and in `flakes`. A
# rejection names those printed before the run that decided it. With
# these, a reader knows a validator that failed in an earlier gate
# (`validator_defects`) passes again, here and now, on this candidate,
# and can clear what it raised for it.
#
# A tree that is not Spawn names its owner-installed inputs (dependencies the
# sandbox cannot download) in `<scenarios-dir>/bind`: absolute directories
# under $HOME, bound read-only at the same path.
#
# Scenarios run inside the tree with SPAWN_BIN (the tree's `spawn`, when the
# build made one) and SPAWN_BASELINE_TREE set. Their output is printed with a
# `| ` prefix. The verdict is one JSON line, last, on stdout; when the
# candidate's task run printed exactly one `METRIC` line on its stdout, the
# verdict carries it as "metric" (the controller reads the metric from the
# verdict only).
#
# Every fact the gate writes (a verdict, host_fault, main red, cannot_judge,
# no_room) begins with its version, `{"v":1,`: a gate outlives the
# integrator that started it (gate v2 step 2), so the one that reads it may
# be newer. A new key is added, never renamed; a change of meaning is v2,
# which a reader that knows only v1 refuses as an abort (crates/spawn-cli/src/gate/mod.rs).
#
# The sandbox. Everything the candidate controls runs inside bubblewrap
# (`bwrap`, required): the build hook, the scenarios and the checks, and
# `cargo metadata` on the candidate's manifests. Inside it the root is
# read-only, /tmp is private, the PID namespace is new (the gate and the
# integrator are not in /proc), the tree under test is the only writable
# path, the base tree is read-only, and /run (the user's runtime directory,
# the docker socket, the system bus), /var/tmp and the host's TMPDIR are
# empty: no Unix socket of the host is reachable but the test database's
# (see "Unix sockets" at `sandbox` below). $HOME is an empty tmpfs
# with an allow-list bound back read-only (see `home_binds` below): the
# Rust toolchain, the install root of node/npm/npx when it lives there,
# and the controller's `scripts` and `web/node_modules` (the controller is
# the directory two levels above the scenarios). The network namespace is
# new: loopback only, so no host service (the live database, serve, the Jev
# relay) is reachable. The checks reach the test database through one Unix
# socket: its own socket file when SPAWN_TEST_DATABASE_URL names a socket
# directory, or, for a TCP URL (127.0.0.1, localhost, [::1], a name), a
# socket the gate forwards to that host and port; inside, the URL names
# that socket. The environment is cleared down to the list below. Cargo
# gets a private CARGO_HOME whose registry and git caches are the real
# ones, read-only, and runs offline: a candidate cannot fetch a new crate or
# rewrite a cached one. The owner's cargo config is not bound: it may name
# a compiler cache (kache) as rustc-wrapper, which has no place in a gate.
# Git reads the gate's own config (an identity, no signing), not the
# owner's.
#
# The candidate's own tests and lints judge it too (check-tests,
# check-clippy), so it may not weaken them:
# - Tests: the number of tests cargo runs may not fall from base to
#   candidate. After the candidate's build, inside the sandbox, each tree
#   runs `cargo test --workspace -- --list --format terse`, and the same
#   with `--ignored`; runnable = listed minus ignored. A test deleted,
#   ignored, commented out, in a file no `mod` includes, or behind
#   `#[cfg(any())]` is not listed. Every runnable test name of the base must
#   be runnable on the candidate too: a renamed test, or one moved to
#   another module path, is refused even when the count holds. A test the
#   diff adds or edits may not have an empty body (`{}`, or only comments,
#   `;` and `()`). The listing comes from the trees' own test binaries, so
#   code that forges libtest's output at start-up could inflate it, and a
#   body that asserts nothing real (`assert!(true)`) is not empty text: this
#   stops weakening, not a forger.
#   A test the owner retired with its feature is named in
#   `<scenarios-dir>/retired-tests` and may go.
#   The base's listing is cached, keyed by the base commit, the toolchain,
#   the sandbox's environment, the listing's arguments and the gate, so only
#   the first gate on a main builds the base's test binaries for it ("tests:
#   what cargo runs" below). The candidate is always listed. When the base's
#   listing is not in the cache, it runs as a job in a host scenario slot
#   beside the candidate's runs, and the tests are judged after them: the
#   verdict waits for it, and only a whole listing accepts (objective 161,
#   "The base's listing as a job beside the runs"). A warm lists the base
#   beside its own runs, so the next gate on that main finds the entry.
# - Lint configuration (text, before anything runs): a change to a
#   `[lints]` / `[workspace.lints]` table (or `lints.` keys) in any
#   Cargo.toml, any change to clippy.toml or .clippy.toml, a new crate-level
#   `#![allow(..)]` / `#![expect(..)]` (or one in `cfg_attr`), or a removed
#   `#![warn|deny|forbid(..)]` is refused. An item-level `#[allow]` is a
#   reviewer's job. A crate new in the candidate (a Cargo.toml with a
#   [package] table the base does not have) must inherit the workspace's
#   lints, `[lints]` with `workspace = true` and nothing else (or the dotted
#   `lints.workspace = true`, or `lints = { workspace = true }`): one without
#   it would be linted by nothing.
#
# Environment (the integrator passes these and nothing else, crates/spawn-cli/src/gate/env.rs):
#   PATH, HOME, LANG, TMPDIR   as usual
#   CARGO_HOME, RUSTUP_HOME    when the toolchain is not under $HOME
#   SPAWN_TEST_DATABASE_URL    the throwaway database the checks may use: a
#                              socket URL (postgres://u:p@%2Fdir/db, or
#                              ?host=/dir) or a TCP one, read by
#                              scripts/pg-url.sh
#   SPAWN_GATE_JOBS            scenarios run at once; spawn integrate always
#                              sets it (its share of the cores, crates/spawn-cli/src/gate/cpu.rs Cpu);
#                              by hand: default min(8, half the cores), 1 on
#                              the shared test server
#   SPAWN_GATE_HOST_JOBS       the host's scenario budget, all gates together
#                              ("Host scenario slots" below); default: the
#                              value every gate is given (SPAWN_GATE_JOBS)
#                              when it is set, else the same default one
#                              gate takes (min(8, half the cores))
#   SPAWN_GATE_SLOT_WAIT_SECS  how long one scenario run may wait for a slot
#                              before the gate says it had no room and exits 5
#                              (whole seconds from 1; default 1800, 30 min).
#                              A seam for the tests, which cannot wait 30
#                              minutes: spawn integrate does not pass it, and
#                              an owner who sets it is changing the bound
#   SPAWN_GATE_TEST_HOLD       the suite's seam: while this file exists, the
#                              build hook's first sandbox with socket masks
#                              waits between its mask check and bwrap (it creates
#                              <file>.held first); spawn integrate never
#                              passes it
#   SPAWN_GATE_TEST_LOST_RUN   the suite's seam: a scenario's file name; the
#                              status of each of its runs is dropped once the
#                              run has ended, as a killed subshell leaves it
#                              ("What is never cached"); spawn integrate
#                              never passes it
#   SPAWN_GATE_SLOT_PRIORITY   normal or low: who claims a slot first ("Host
#                              scenario slots"); default low for --base-only
#                              (a warm), normal for every other gate
#   SPAWN_GATE_BUILD_JOBS      CARGO_BUILD_JOBS for the build hook and the
#                              test listing, inside the sandbox (whole number
#                              from 1); unset by default (cargo's own, every
#                              core), and 1 for --base-only, whatever is set
#   SPAWN_GATE_REUSE           0: no regression's result is taken from the
#                              base ("Results reused from the base"), all
#                              are run; default 1. On by default because a
#                              scenario is reused only when the owner
#                              declared what it reads (`# reads:`), so with
#                              no declaration nothing changes; spawn
#                              integrate does not pass it
#   SPAWN_GATE_BASE_CHECK      a check's file name (check-<name>.sh, one of
#                              the scenarios): run on the base before the
#                              candidate, the check a source's red row names
#                              ("main is red", the integrator sets it): its
#                              verdict says `base_check` when it passes, and
#                              two runs that fail alike are main_red (exit 6).
#                              The integrator sets it for a red row whose main
#                              has since moved (the confirmation that the new
#                              main is green again, which clears the row) and
#                              for the interval-only legacy probe; a task
#                              candidate judged on the still-red matching main
#                              instead gets SPAWN_GATE_RED_UNSOLVED (issue
#                              #373). If both are set together the base
#                              pre-check does not abort: the red is the diff
#                              baseline and the candidate is judged under
#                              red-unsolved semantics (defense in depth).
#   SPAWN_GATE_RED_UNSOLVED    1: a check main is red on (it fails twice on
#                              the base with the same failing tests) is
#                              unsolved on the base, not a regression and no
#                              stop, while the candidate's runs fail only
#                              tests main's red runs fail: the gate says so
#                              and judges the rest. A test the candidate
#                              newly fails in it, or a run naming no failed
#                              test, is a regression (new_failures).
#                              The integrator sets it for an owner's gated
#                              push (design-owner-push-between-gates.md) and,
#                              since issue #373, for a ready task's probe of
#                              a candidate on a source whose current main is
#                              still red on that check: a candidate SHA the
#                              red row's probed_candidates ledger has not
#                              recorded is judged immediately (the fresh-SHA
#                              bypass of the hourly probe interval), and a
#                              SHA already probed keeps the backoff. This is
#                              what lets a "Make main green" repair candidate
#                              be judged at all instead of the probe stopping
#                              at the base check.
#   SPAWN_GATE_OWNER_CANDIDATE 1: the candidate is the owner's own push, so a
#                              validator defect ("Three classes of a failing
#                              regression") does not end the gate: the rest
#                              is judged and the verdict names the validator.
#                              Unset or 0, a task's candidate: no verdict on
#                              a validator defect (exit 6). The integrator's
#                              to set, for an owner's gated push only;
#                              SPAWN_GATE_RED_UNSOLVED says nothing of it
#                              (that one is about a check main is red on).
#                              spawn integrate does not pass it yet
#   SPAWN_GATE_PG_IMAGE        the test server's docker image: the gate runs a
#                              server of its own from it (GitHub issue #6),
#                              and SPAWN_TEST_DATABASE_URL is not used
#   SPAWN_GATE_PG_BIN          or, on a host without docker, the directory of
#                              the test server's programs (postgres, initdb;
#                              /usr/lib/postgresql/16/bin): the same, from
#                              those
#   SPAWN_GATE_VERDICT         a file in a directory the integrator owns; the
#                              verdict is written there too, and the
#                              integrator believes that file only, and only
#                              when the gate exits 0. The directory is hidden
#                              from the sandbox.
#
# Base only (`--base-only`): the base phase alone, for the base cache: the
# results the next gates on that base take from it. deploy/deploy.sh starts
# one in the background once it moved main, and spawn integrate after each
# landing and each owner's landing (`source.moved`). It is a warm: one job,
# CARGO_BUILD_JOBS=1, and the last to claim a host scenario slot, so its
# footprint is at most one slot no gate is waiting for and one compiler job. Exit 0 with no verdict (none is
# written, whatever SPAWN_GATE_VERDICT says), 4 on a harness error, 3 as
# below.
#
# Base keys (`--base-keys`): the base-phase cache key of every objective
# this gate would judge, one `key <scenario> <sha256>` line each, printed
# after the same setup a gate makes (the exports, the socket scan, and the
# toolchain probe inside the sandbox, whose log lines precede the keys),
# with no build, no scenario run and no verdict. Two hosts compute the same
# key exactly when a base result taken on one is a cache hit on the other:
# `--base-keys` lets callers compare two hosts' keys before shipping gates
# between them. Exit 0, 3 as below.
#
# Exit status: 0 with a verdict. 5 means no room to judge now: TMPDIR has
# less than SPAWN_GATE_MIN_FREE_GB free (scripts/disk.sh gate_room). The
# gate exits before it makes any scratch or runs any candidate code, after
# it writes one JSON line to SPAWN_GATE_VERDICT:
#   {"v":1,"no_room":true,"free_kb":<n>,"min_gb":<n>,"tmpdir":"<dir>"}
# When that write fails (no room at all), it still exits 5. The integrator
# records `no_room` from that exit status with that file, or, with no
# readable file, from its own measure of TMPDIR under the floor (crates/spawn-cli/src/gate/). It is no verdict and does not count toward a mission's halt.
# Any other status is an infrastructure failure (no bwrap, a git error, a
# missing bind directory, a bad SPAWN_GATE_MIN_FREE_GB, a killed gate), which
# the integrator records as an abort that counts. A gate whose own tree is
# under /tmp, /run or /var/tmp — itself or below it — or under the host's
# TMPDIR when that is not /tmp refuses up front (exit 3, below): the sandbox
# empties those, so it could not read its own scripts there and would
# compute base keys no other host matches — silently.

set -eu

# A transient spawn-gate unit (systemd-run --user --unit=spawn-gate-*) starts at the user manager's soft RLIMIT_NOFILE of 1024, and check-tests' thousand-connection stress tests open more (EMFILE in a destructor aborted the test binary).
# Raise the soft limit to the hard one here: every child the gate starts (scenarios, cargo test, the bwrap sandboxes) inherits rlimits.
# shellcheck disable=SC3045 # dash's ulimit implements -n/-H (POSIX's ulimit names only -f)
ulimit -n "$(ulimit -Hn)" 2>/dev/null || :

# A gate whose own tree the sandbox empties cannot judge: toolchain() reads
# scripts/pg-url.sh through `$(dirname "$0")/..` inside the sandbox, and from
# a root the sandbox empties there it finds nothing. Those roots are /tmp,
# /run and /var/tmp, and the host's TMPDIR when that is not /tmp
# (`sandbox()` below masks it whole). A tree that *is* such a root is in it
# as much as one under it. The toolchain block then says "server:
# unreadable", the base cache key is like no other host's, and every
# scenario runs again in every gate, silently (measured 2026-11-08: the same
# base from /var/tmp gave 30 of 30 different keys, every tool version
# identical). Refuse up front, exit 3, naming the root and the reason — and no
# advice about where to run it instead: where a gate may run from is the
# caller's to know.
gate_root=$(cd "$(dirname "$0")/../.." && pwd) || {
    echo "gate: cannot resolve the directory of $0" >&2
    exit 3
}
# NOTE: scripts/rsi/gate-bin.sh is sourced MUCH later (just before the
# spawn-gate binary resolution below), AFTER the masked-root/TMPDIR refusals
# and the --base-only/--base-keys CLI checks. A runnable fixture may copy only
# gate.sh (the masked-root regression fixtures in test-gate.sh deliberately do
# not copy gate-bin.sh) and must reach the early root diagnostic instead of
# failing on a missing sourced library (Codex R3 P1 #1).
masked_root() {
    printf 'gate: refusing to run from %s: %s; the gate could not read its own scripts there (scripts/pg-url.sh) inside the sandbox, so its toolchain block would say "server: unreadable" and every base key it computed would be one no other host matches\n' "$gate_root" "$1" >&2
    exit 3
}
case "$gate_root" in
/tmp | /tmp/* | /run | /run/* | /var/run | /var/run/* | /var/tmp | /var/tmp/*)
    masked_root "it is under /tmp, /run or /var/tmp, roots the sandbox empties"
    ;;
esac
# The host's TMPDIR is emptied too when it is /tmp's job to be the gateway's
# scratch: `sandbox()` masks it whole unless it is /tmp (or /).
case "${TMPDIR-}" in
'' | / | /tmp | /tmp/) ;;
*)
    tmpdir_root=$(cd "$TMPDIR" 2>/dev/null && pwd) || tmpdir_root=$TMPDIR
    case "$gate_root" in
    "$tmpdir_root" | "$tmpdir_root"/*)
        masked_root "it is under the host's TMPDIR ($tmpdir_root), which the sandbox empties too (TMPDIR is not /tmp)"
        ;;
    esac
    ;;
esac

# Base-only (`gate.sh --base-only <bare-repo> <base-commit> <scenarios-dir>`):
# the base phase alone, for the base cache (see "Base only" below). The
# candidate is the base itself, so every check of the diff passes on an
# empty one, and no verdict is written.
base_only=""
if [ "${1-}" = --base-only ]; then
    shift
    if [ $# -ne 3 ]; then
        echo "usage: gate.sh --base-only <bare-repo> <base-commit> <scenarios-dir>" >&2
        exit 3
    fi
    base_only=1
    set -- "$1" "$2" "$2" "$3"
    unset SPAWN_GATE_VERDICT
fi

# Base keys (`gate.sh --base-keys <bare-repo> <base-commit> <scenarios-dir>`):
# the key every objective's base result would be cached under, printed and
# nothing run. The candidate is the base, as in --base-only.
base_keys_only=""
if [ "${1-}" = --base-keys ]; then
    shift
    if [ $# -ne 3 ]; then
        echo "usage: gate.sh --base-keys <bare-repo> <base-commit> <scenarios-dir>" >&2
        exit 3
    fi
    base_keys_only=1
    set -- "$1" "$2" "$2" "$3"
    unset SPAWN_GATE_VERDICT
fi

repo=$1
baseline=$2
candidate=$3
scenarios=$4
# Without its trailing slashes ("dir/", as a hand run may type it): every
# scenario's path below is "$scenarios"/<name>, and the main-red index is
# written only for a scenario whose dirname is $scenarios, which "dir//071.sh"
# (dirname "dir") never was, so red never fired on such a run.
while [ "${#scenarios}" -gt 1 ] && [ "${scenarios%/}" != "$scenarios" ]; do
    scenarios=${scenarios%/}
done
scenario=${5-}

blank_revision() {
    # Match Rust char::is_whitespace as UTF-8 bytes under C, in every caller locale.
    # Newlines are removed first because grep matches one line at a time.
    blank_flat=$(printf '%s' "$1" | LC_ALL=C tr -d '\012')
    [ -z "$blank_flat" ] && return 0
    printf '%s' "$blank_flat" |
        LC_ALL=C grep -Eq '^([[:space:]]|| | | | | | | | | | | | | | | | | |　)+$'
}
require_revision() {
    if blank_revision "$2"; then
        echo "gate: $1 revision is empty or whitespace" >&2
        exit 64
    fi
}
require_revision base "$baseline"
require_revision candidate "$candidate"

if ! command -v bwrap >/dev/null 2>&1; then
    echo "gate: bwrap is required to run candidate code" >&2
    exit 3
fi

. "$(dirname "$0")/../disk.sh"

# norm_int <n>: canonical decimal without leading zeros (POSIX sed, no bash
# arithmetic base surprises): `010` -> `10`, `000`/empty -> `0`. The no-room
# fact's JSON numbers must not carry leading zeros (JSON forbids them), and
# the floor arithmetic below must read 010 as ten.
norm_int() {
    printf '%s' "${1-}" | sed -e 's/^0*//' -e 's/^$/0/'
}
# no_room_json <dir> <free_kb> <min_gb>: the v1 no-room fact line, the same
# shape crates/spawn-cli/src/gate/facts.rs `no_room` parses
# ({"v":1,"no_room":true,"free_kb":<n>,"min_gb":<n>,"tmpdir":"<dir>"}).
# The directory is JSON-escaped (control bytes stripped, backslashes and
# quotes escaped) so an odd TMPDIR cannot break the line; the numbers are
# canonical whole KiB/GiB.
no_room_json() {
    nrj_dir=$1
    nrj_free=$(norm_int "$2")
    nrj_min=$(norm_int "$3")
    printf '{"v":1,"no_room":true,"free_kb":%s,"min_gb":%s,"tmpdir":"%s"}' \
        "$nrj_free" "$nrj_min" \
        "$(printf '%s' "$nrj_dir" | tr -d '\000-\037' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')"
}
# emit_no_room <dir> <free_kb> <min_gb>: emit the terminal no-room fact. The
# caller measures <free_kb> first (truthful, before any reclamation). Here we
# then reclaim the large build-target trees on the shared scratch filesystem
# BEFORE writing the verdict file: on a 100%-full tmpfs the verdict write (and
# the node's capture of it, NB9) can otherwise fail. The write stays best
# effort (`|| :`) under `set -eu`; the JSON is always printed to stdout, and
# no_room_emitted tells the EXIT trap not to append timing lines after it, so
# the fact is the last nonempty stdout line the integrator's fallback reads.
emit_no_room() {
    enr_json=$(no_room_json "$@")
    if [ -n "${work-}" ] && [ -d "$work" ]; then
        rm -rf "$work/base-target" "$work/candidate/target" "$work/baseline/target" 2>/dev/null || :
    fi
    if [ -n "${SPAWN_GATE_VERDICT-}" ]; then
        printf '%s\n' "$enr_json" >"$SPAWN_GATE_VERDICT" 2>/dev/null || :
    fi
    printf '%s\n' "$enr_json"
    no_room_emitted=1
}
# enospc_in_log <log>...: 0 when any named build/listing log carries the
# host's ENOSPC signature from the toolchain: the kernel errno text
# rustc/cargo/ld print ("No space left on device"), its `os error 28` form,
# or an explicit ENOSPC marker.
enospc_in_log() {
    grep -E -q 'No space left on device|os error 28|ENOSPC' "$@" 2>/dev/null
}
# no_room_enospc <trusted|candidate> <room-dir> <log>...: at a failed
# build/listing site, turn a toolchain ENOSPC failure into the exit-5
# no-room fact.
#
# Trusted phases (the base tree is owner-landed main: the upfront base build
# and the asynchronous base listing in listing_printed) may classify from the
# log signature alone; the df measure only fills the fact's free_kb (a failed
# probe reports 0).
#
# Untrusted candidate phases (the candidate build and candidate listing) let
# candidate-controlled code put arbitrary text in the log (e.g.
# compile_error!("No space left on device")), so a signature is not proof:
# the df probe must succeed with a valid KiB count AND the filesystem holding
# <room-dir> must be genuinely under the room floor — SPAWN_GATE_MIN_FREE_GB
# GiB (the same floor scripts/disk.sh gate_room uses; 0 disables the GiB
# floor and this guard still requires under 64 MiB headroom). Otherwise the
# function returns 1 and the caller keeps its ordinary candidate rejection.
no_room_enospc() {
    nre_mode=$1
    nre_dir=$2
    shift 2
    enospc_in_log "$@" || return 1
    nre_free_raw=$(disk_free_kb "$nre_dir" 2>/dev/null) || nre_free_raw=""
    nre_min=$(norm_int "${SPAWN_GATE_MIN_FREE_GB:-10}")
    if [ "$nre_mode" = candidate ]; then
        case $nre_free_raw in '' | *[!0-9]*) return 1 ;; esac
        if [ "$nre_min" -gt 0 ]; then
            nre_floor_kb=$((nre_min * 1048576))
        else
            nre_floor_kb=65536
        fi
        [ "$nre_free_raw" -lt "$nre_floor_kb" ] || return 1
        nre_free=$nre_free_raw
    else
        case $nre_free_raw in '' | *[!0-9]*) nre_free=0 ;; *) nre_free=$nre_free_raw ;; esac
    fi
    emit_no_room "$nre_dir" "$nre_free" "$nre_min"
    exit 5
}
room=0
gate_room || room=$?
case $room in
0) ;;
2)
    # No room to judge now: a fact, written where only the integrator reads
    # it (no candidate code has run), and a status of its own. A disk with
    # no room at all may refuse the write: the status stays 5, and the
    # integrator measures the free space itself.
    emit_no_room "$disk_dir" "$disk_free" "$disk_min_gb"
    exit 5
    ;;
*) exit 3 ;;
esac
work=$(gate_scratch)
# Stage timing in the format every suite shares (scripts/stage.sh): one
# `| stage gate <result> <ms>ms <name>` line as each section ends, and a
# total with the verdict.
STAGE_PREFIX="| "
# shellcheck source=scripts/stage.sh
. "$(dirname "$0")/../stage.sh"
gate_started=$(stage_now)
# Where the time goes, said once at the end (`gate_times`): the base's
# stages (its build and scenario runs, all skipped on a cache hit), the
# candidate's (its build, the test listing of both trees, its scenarios),
# and the setup: the time before the first stage or phase (exports, the
# socket scan, and the static checks, which all come before it: the
# build-time code check, lint_config, crate-level lints). Each is its own
# measure, so the three need not add up to the total. Time between stages
# that belongs to neither phase (the base results read from the cache,
# for one) is in the total only.
# stage_emit is stage.sh's, with the sum kept.
base_ms=0
candidate_ms=0
base_runs=0
# bar <prefix> [<file>]: each line of <file> (stdin when none) after
# <prefix>, every line ending in a newline, a last line written without one
# too. Every log, scenario output or build output the gate copies into its
# own output goes through it, so the stage line printed next always starts
# on a line of its own (objective 208 (a): sed kept a last line with no
# newline, and the stage line was glued onto the scenario's last words).
# The prefix goes through the environment: awk -v would read its
# backslashes.
bar() {
    BAR_PREFIX=$1 awk '{ print ENVIRON["BAR_PREFIX"] $0 }' ${2+"$2"}
}
stage_emit() { # <suite> <result> <ms> <name>
    case "$4" in
    total) ;;
    "base: build") base_ms=$((base_ms + $3)) ;;
    base:*) base_ms=$((base_ms + $3)) base_runs=$((base_runs + 1)) ;;
    *) candidate_ms=$((candidate_ms + $3)) ;;
    esac
    printf '%sstage %s %s %sms %s\n' "${STAGE_PREFIX-}" "$1" "$2" "$3" "$4"
    if [ -n "${SPAWN_STAGE_LOG-}" ]; then
        printf '{"suite":"%s","stage":"%s","result":"%s","ms":%s}\n' \
            "$(stage_json "$1")" "$(stage_json "$4")" "$(stage_json "$2")" "$3" >>"$SPAWN_STAGE_LOG"
    fi
}
times_said=""
gate_times() {
    [ -z "$times_said" ] || return 0
    times_said=1
    # A phase still running (the gate ends inside it: a kill, an exit from
    # a job's printer) is its wall clock so far, never the sum of its
    # overlapping runs' own times.
    if [ "${phase_started:-0}" -gt 0 ]; then phase_time "$phase_open"; fi
    total_ms=$(($(stage_now) - gate_started))
    # Setup is its own measure: the time before the gate's first stage, never
    # what is left of the total once the phases are taken off (they overlap
    # it and each other, which made it negative: "setup -416 s").
    [ -n "${setup_ms-}" ] || setup_ms=$total_ms
    echo "| gate time: base $((base_ms / 1000)) s ($base_runs scenario runs," \
        "$(printf '%s' "${from_cache-}" | wc -w | tr -d ' ') results from the cache)," \
        "candidate $((candidate_ms / 1000)) s, setup $((setup_ms / 1000)) s" \
        "(exports, socket scan, static checks), total $((total_ms / 1000)) s"
    # A sandbox started again after a masked path went away (`sandbox`):
    # said in the gate's own output whatever the command's log shows.
    if [ -s "${work-}/sandbox-retries" ]; then
        bar '| ' "$work/sandbox-retries"
    fi
}
# section <name>: a gate stage starts (and the one before it ends as ok).
section() {
    # The first stage ends the setup (exports, socket scan, static checks).
    [ -n "${setup_ms-}" ] || setup_ms=$(($(stage_now) - gate_started))
    stage_open gate "$1"
    echo "| == $1"
}
trap 'stage_close aborted; gate_times; rm -rf "$work"' EXIT
# A signal ends the gate through its EXIT trap, so the work directory goes
# too, whatever the shell (bash runs EXIT on a fatal signal, dash does not).
# SIGKILL leaves the directory: spawn-maintenance.timer removes it.
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
# Sandboxed git reads this, never the owner's ~/.gitconfig.
cat >"$work/gitconfig" <<'EOF'
[user]
	name = spawn-gate
	email = gate@localhost
[init]
	defaultBranch = main
[commit]
	gpgsign = false
[tag]
	gpgsign = false
EOF
# The transcript archive's and the store's location tool (objective 175):
# in the sandbox an empty stand-in that places no credential value, so no
# scenario depends on what the host's installed collector finds under the
# sandbox's empty HOME. A scenario that names its own (175.sh, 196.sh)
# overrides it. SPAWN_GATE_SANDBOX=1 is what lets the binary honour a
# stand-in at all; deploy, the loop units and live never set it.
cat >"$work/empty-locations.py" <<'EOF'
import json
print(json.dumps({"sources": [], "entries": [], "missing": [], "unreadable": [], "accepted": [],
                  "accepted_paths": [], "watch": [], "probe": []}))
EOF
echo "| archive locations: an empty stand-in tool (no credential places) unless a scenario sets its own"

metric=""
# The verdict/fact name arrays are accumulated as one RAW name per line in
# these scratch files; the trusted spawn-gate emitter
# (`emit-verdict`/`load-sensitive-record`) reads them, applies the legacy
# control-character rule and builds the v1 JSON arrays in the old order. Empty
# files serialize as absent keys, exactly as the old empty fragment vars did.
: >"$work/list-flakes"
: >"$work/list-passed"
: >"$work/list-reused"
: >"$work/list-validator-defects"
: >"$work/list-quarantined"
: >"$work/list-red-scenarios"
: >"$work/list-verified-tests"
: >"$work/list-load-sensitive.jsonl"

# gate_ensure_bin: point SPAWN_GATE_BIN at the trusted spawn-gate binary for
# the verdict/fact and cache-key calls. The main flow resolves and pins it
# through scripts/rsi/gate-bin.sh at the static-stage block (below); the
# early argument-validation verdicts run before that block, so a bare hand
# run resolves the same trust chain lazily here and pins into the same
# invocation-private scratch directory. The suite and the controller export
# an already-resolved strict SPAWN_GATE_BIN, so this is then one inline
# strict predicate (the gate-bin.sh function is not sourced yet at the early
# call sites; duplicating its three tests here keeps those paths silent).
gate_ensure_bin() {
    case "${SPAWN_GATE_BIN-}" in
    /*)
        if [ ! -L "$SPAWN_GATE_BIN" ] && [ -f "$SPAWN_GATE_BIN" ] && [ -x "$SPAWN_GATE_BIN" ]; then
            return 0
        fi
        ;;
    esac
    # shellcheck source=scripts/rsi/gate-bin.sh
    . "$(dirname "$0")/gate-bin.sh"
    gate_lazy_bin=$(gate_rust_bin) || {
        echo "gate: spawn-gate binary is required for verdict/key emission (set SPAWN_GATE_BIN or build from $gate_root)" >&2
        exit 3
    }
    gate_lazy_pin=$(gate_pin_binary "$gate_lazy_bin" "$work/gate-bin-pin") || {
        echo "gate: cannot pin the resolved spawn-gate binary: $gate_lazy_bin" >&2
        exit 3
    }
    export SPAWN_GATE_BIN="$gate_lazy_pin"
}
# Early strict validation of an explicit SPAWN_GATE_BIN injection. The
# setup phase's socket scan (below) is the gate's first sandbox call and
# builds its bwrap pin bind from this value; a relative, missing or
# symlinked pin is a caller configuration error that must abort here with
# exit 3 and gate-bin.sh's exact rule phrase (the scripts/rsi/test-gate.sh
# trust-chain cases). Without this, sandbox_once's pin rejection returns
# before sandbox_started is initialized, and sandbox()'s
# `[ -z "$sandbox_started" ]` tripped `set -u` (dash exits 2) while the
# scan's `2>/dev/null` swallowed the rule phrase. gate_ensure_bin's inline
# predicate is the same strict test gate-bin.sh uses, so the masked-root
# fixtures that copy only gate.sh and already exited at the root refusal
# above never need the library sourced at this point.
if [ -n "${SPAWN_GATE_BIN-}" ]; then
    gate_ensure_bin
fi

# verdict <accepted|rejected> [reason]: the verdict names the commits it
# judged, resolved, so a reader can check what it is about (deploy.sh does).
# The v1 JSON line (key order, escaping, the verdict file atomic write and the
# exit code) is produced byte-for-byte by `spawn-gate emit-verdict`; this
# wrapper keeps the stage bookkeeping and the sandbox-never-started preamble.
# The helper exits with the emitter's status itself (like host_fault /
# main_red / cannot_judge): 0 for a written verdict, 3 if the verdict file
# could not be written (P1-2 — never continue as if the verdict landed, or
# the integrator would read a stale file). Call sites' trailing `exit 0` is
# then only the ordinary success path.
verdict() {
    # A step whose sandbox never started is evidence the gate does not
    # have: no verdict, accepted or rejected, stands on it.
    if [ -z "${sandbox_checked-}" ] && [ -s "$work/sandbox-never-started" ]; then
        sandbox_fault "$work/sandbox-never-started"
    fi
    # The open section passed unless the verdict is a rejection of it.
    if [ "$1" = accepted ]; then stage_close ok; else stage_close "$1"; fi
    gate_times
    stage_emit gate "$1" "$(($(stage_now) - gate_started))" total
    gate_ensure_bin
    emit_rc=0
    "$SPAWN_GATE_BIN" emit-verdict "$1" \
        --base "$base_commit" \
        --candidate "$candidate_commit" \
        --reason "${2-}" \
        --metric "$metric" \
        --flakes-file "$work/list-flakes" \
        --passed-file "$work/list-passed" \
        --reused-file "$work/list-reused" \
        --validator-defects-file "$work/list-validator-defects" \
        --quarantined-file "$work/list-quarantined" \
        --main-red-file "$work/list-red-scenarios" \
        --base-check "${base_check_passed-}" || emit_rc=$?
    if [ "$emit_rc" -eq 0 ] && [ "$1" = accepted ] && [ -n "${SPAWN_GATE_VERDICT-}" ] &&
        [ -f "$SPAWN_GATE_VERDICT" ] && [ -s "$work/list-verified-tests" ]; then
        LC_ALL=C sort -u "$work/list-verified-tests" >"$work/list-verified-tests.sorted"
        if [ -s "$work/list-verified-tests.sorted" ] &&
            awk '
                NR == FNR {
                    if ($0 ~ /^[A-Za-z0-9_:-]+$/) {
                        arr = arr (arr ? "," : "") "\"" $0 "\""
                    }
                    next
                }
                {
                    if (arr != "" && sub(/}[[:space:]]*$/, "")) {
                        if ($0 ~ /^\{[[:space:]]*$/) {
                            print $0 "\"verified_tests\":[" arr "]}"
                        } else {
                            print $0 ",\"verified_tests\":[" arr "]}"
                        }
                    } else {
                        print $0
                    }
                }
            ' "$work/list-verified-tests.sorted" "$SPAWN_GATE_VERDICT" >"$SPAWN_GATE_VERDICT.new" &&
            [ -s "$SPAWN_GATE_VERDICT.new" ]; then
            mv -f "$SPAWN_GATE_VERDICT.new" "$SPAWN_GATE_VERDICT"
        else
            rm -f "$SPAWN_GATE_VERDICT.new"
        fi
    fi
    exit "$emit_rc"
}

# host_fault <scenario> <on> <runs> <reason> [<evidence> [<tree>]]: no verdict on the candidate,
# a fact about the host or the harness instead (exit 6), written where a
# verdict would be: `{"host_fault":true,"scenario","on","runs","reason",
# "base","candidate"}`. `on` is where it failed: `base` (a scenario's
# harness error on the base, before any candidate code ran: its runs did
# not agree, or it exited neither 0 nor 1), `candidate and base` (a check
# that failed twice on the candidate and once on the base), `sandbox` (a
# sandbox that never started its command, with the evidence
# `sandbox_never_started`: "A sandbox that never started its command") or
# `test server` (the gate's own server did not start, with the evidence
# `test_server_never_started` and the start as its tree: start_server). The
# integrator
# believes the fact only from its own verdict file with exit 6 (the sandbox
# never sees that file) and records `host_fault`: retried after a backoff,
# counted toward no halt (crates/spawn-cli/src/gate/mod.rs `HOST_FAULT_EXIT`).
host_fault() {
    # Base only judges no candidate and writes no verdict file: no
    # verdict, as before (exit 4).
    if [ -n "$base_only" ]; then
        echo "| $4"
        exit 4
    fi
    stage_close host_fault
    gate_times
    stage_emit gate host_fault "$(($(stage_now) - gate_started))" total
    gate_ensure_bin
    # The emitter builds the same v1 host-fault line (including the
    # accumulated validator-defect and main-red-scenario arrays) and exits 6.
    "$SPAWN_GATE_BIN" emit-verdict host-fault \
        --scenario "$1" --on "$2" --runs "$3" --reason "$4" \
        --evidence "${5-}" --tree "${6-}" \
        --validator-defects-file "$work/list-validator-defects" \
        --main-red-file "$work/list-red-scenarios" \
        --base-check "${base_check_passed-}" \
        --base "$base_commit" --candidate "$candidate_commit"
    exit $?
}

# main_red <scenario> <runs> <failures file>: main is red on a check, a
# fact about the base, not a verdict on the candidate (exit 6), written
# where a verdict would be: `{"host_fault":true,"scenario","on":"main",
# "runs","reason","failures":[{"test","message"}],"base","candidate"}`. The
# check failed twice on the base and the two runs share failing tests
# (shared_failed); <failures file> holds those, `FAILED <test>: <message>`,
# at most 20 of them in the fact. The integrator tells a red main from a
# host's fault by the failures' classes and the test server's log, and
# records `source.main_red` (crates/spawn-cli/src/gate/failure.rs `GateFailure::MainRed`).
main_red() {
    if [ -n "$base_only" ]; then
        echo "| $1 fails on the base twice ($2): main is red on it"
        exit 4
    fi
    stage_close host_fault
    gate_times
    stage_emit gate host_fault "$(($(stage_now) - gate_started))" total
    gate_ensure_bin
    # The failures file holds the shared `FAILED <test>: <message>` lines
    # (at most 20 are serialized); the emitter parses them with the same
    # awk/parameter rules and exits 6.
    "$SPAWN_GATE_BIN" emit-verdict main-red \
        --scenario "$1" --runs "$2" \
        --reason "$1 fails on the base twice ($2), with the same failing tests: main is red on it, not a verdict on the candidate" \
        --failures-file "$3" \
        --main-red-file "$work/list-red-scenarios" \
        --base-check "${base_check_passed-}" \
        --base "$base_commit" --candidate "$candidate_commit"
    exit $?
}

# shared_failed <out> <out> <dest>: the `FAILED <test>: …` lines of the first
# run whose test the second run failed too (check-tests.sh prints one per
# failing test); <dest> empty when they share none. 0 when they share one.
# new_failures <main-red> <out>...: for an owner's push
# (SPAWN_GATE_RED_UNSOLVED), the tests the candidate's runs fail (`FAILED
# <test>:`) that main's red runs do not, one a line, first seen first; a
# candidate run with no FAILED line names nothing it failed, so it says so
# (`(no FAILED line)`). Nothing when every candidate failure is main's own
# (rev-b F1 on bfbda5cb: the red check was skipped whatever the candidate
# broke inside it).
# The four line classifiers below are ported byte-for-byte into
# `spawn-gate classify-failures` (standalone thinkseek/spawn-gate release),
# including output framing, the no-trailing-newline `names` shape and the
# `shared` exit code (0 iff the destination is non-empty). The wrappers keep
# the shell call shapes and argument order.
new_failures() {
    gate_ensure_bin
    "$SPAWN_GATE_BIN" classify-failures new "$@"
}
# crashed_lines <out>...: the `CRASHED <target>: …` summary lines a candidate
# run printed (a test binary aborted or was killed without naming a test),
# first seen first, deduped. Under SPAWN_GATE_RED_UNSOLVED the red baseline
# tracks FAILED test names only, so a CRASHED binary is never explained by
# main's red: any candidate CRASHED line is an unexplained failure and the
# candidate is rejected (Codex High CR R1 P1).
crashed_lines() {
    gate_ensure_bin
    "$SPAWN_GATE_BIN" classify-failures crashed "$@"
}
shared_failed() {
    gate_ensure_bin
    "$SPAWN_GATE_BIN" classify-failures shared "$@"
}

# failed_names <out>: the first five tests a run names failed (`FAILED
# <test>:`), on one line with no trailing newline.
failed_names() {
    gate_ensure_bin
    "$SPAWN_GATE_BIN" classify-failures names "$1"
}

# cannot_judge <scenario> <runs> [<prerequisite> [<reason>]]: the scenario says this
# host cannot judge it here (029: no systemd user manager in the sandbox),
# or the host lacks a <prerequisite> it declares ("Preflight"), so the gate
# states that as the fact and exits 6, no verdict: `{"cannot_judge":true,
# "scenario","runs"[,"prerequisite"],"base","candidate"}`. Exit 6 is the
# host-fault exit too; the fact's key says which one this is (crates/spawn-cli/src/gate/failure.rs
# `cannot_judge`, `host_fault`), and the integrator records the evidence
# `cannot_judge` for it.
cannot_judge() {
    stage_close cannot_judge
    gate_times
    stage_emit gate cannot_judge "$(($(stage_now) - gate_started))" total
    gate_ensure_bin
    # The load-sensitive JSONL is the accumulated `load-sensitive-record`
    # lines (one per load-sensitive scenario); the emitter embeds them as the
    # `load_sensitive` array and exits 6.
    "$SPAWN_GATE_BIN" emit-verdict cannot-judge \
        --scenario "$1" --runs "$2" \
        --prerequisite "${3-}" --reason "${4-}" \
        --load-sensitive-file "$work/list-load-sensitive.jsonl" \
        --main-red-file "$work/list-red-scenarios" \
        --base-check "${base_check_passed-}" \
        --base "$base_commit" --candidate "$candidate_commit"
    exit $?
}

# What the verdict is about: both commits, resolved once.
base_commit=$(git --git-dir="$repo" rev-parse --verify --quiet "$baseline^{commit}") || {
    echo "gate: no commit $baseline in $repo" >&2
    exit 3
}
candidate_commit=$(git --git-dir="$repo" rev-parse --verify --quiet "$candidate^{commit}") || {
    echo "gate: no commit $candidate in $repo" >&2
    exit 3
}

# The controller resolves these paths against its own checkout. A relative
# path would resolve inside the tree under test.
for path in "$scenarios" ${scenario:+"$scenario"}; do
    case "$path" in
    /*) ;;
    *)
        verdict rejected "scenario path is not absolute"
        exit 0
        ;;
    esac
done
if [ ! -d "$scenarios" ]; then
    verdict rejected "scenarios directory is missing"
    exit 0
fi
if [ -n "$scenario" ] && [ ! -f "$scenario" ]; then
    verdict rejected "scenario is missing"
    exit 0
fi

cargo_home=${CARGO_HOME:-$HOME/.cargo}
rustup_home=${RUSTUP_HOME:-$HOME/.rustup}
# The base's objective results (see "The base's result" below): written
# here, outside the sandbox, which never sees this directory.
base_cache=${XDG_CACHE_HOME:-$HOME/.cache}/spawn/gate-base
mkdir -p "$base_cache"
chmod 700 "$base_cache"
base_cache=$(cd "$base_cache" && pwd -P)
# Main red on a scenario (046's lesson: from 62516f9 Supply PA's 046 failed
# on main, and every gate read it as "unsolved on the base", an objective
# not yet met, so nothing guarded it). Beside the base cache, the base
# commits of this repository on which each scenario was solved, with what
# else decided that result (the scenario's base cache key without the
# commit: its blob, the gate, the toolchain, the scenarios directory's other
# files, the binds, the files it names), newest last, at most 50 a
# scenario: `gate-solved/<root>/<name>`,
# the repository named by its root commit, so another project's 046.sh is
# another file. A scenario unsolved on this base that was solved, with the
# same key, on one of this base's ancestors was broken by something that
# landed or was pushed since: main is red on it. The gate says so ("main
# red: <name>") and the verdict lists it (`main_red_scenarios`), where an unsolved
# objective says neither; the candidate is judged as before (main's failure
# is not the candidate's). The index is not the base cache: spawn-
# maintenance's expiry of entries leaves it; it holds at most 50 lines a
# scenario. The base cache's entries cannot say it: their
# key holds the base commit, and nothing there says which commits were
# main.
solved_root=$(git --git-dir="$repo" rev-list --max-parents=0 "$base_commit" 2>/dev/null | LC_ALL=C sort | head -n 1)
# Beside the base cache, not in it (its entries are the files directly in
# it), and hidden from the sandbox the same way (a tmpfs over it, below).
solved_base=$(dirname "$base_cache")/gate-solved
solved_dir=""
if [ -n "$solved_root" ] && mkdir -p "$solved_base/$solved_root" 2>/dev/null; then
    chmod 700 "$solved_base"
    solved_base=$(cd "$solved_base" && pwd -P)
    solved_dir=$solved_base/$solved_root
fi
# Main-red scenario names accumulate as raw lines in
# "$work/list-red-scenarios" (initialized with the other verdict lists).
# A known failure first (see the header): the record, per repository and
# set of scenario names, in the solved index's directory, which the sandbox
# never sees; and the scenario it names, when these scenarios still have it.
known_failure_file=""
known_failure=""
if [ -n "$solved_dir" ]; then
    known_failure_file=$solved_dir/.known-failure.$(cd "$scenarios" && ls | grep '\.sh$' | LC_ALL=C sort |
        sha256sum | cut -c1-16)
    known_failure=$(sed -n '1p' "$known_failure_file" 2>/dev/null) || known_failure=""
    case "$known_failure" in
    */* | '') known_failure="" ;;
    *) [ -f "$scenarios/$known_failure" ] || known_failure="" ;;
    esac
fi
# known_failure_note <scenario>: on record for the next gate. One that
# cannot be written costs the next gate its order, not this one its answer.
known_failure_note() {
    [ -n "$known_failure_file" ] || return 0
    if ! { basename "$1" >"$known_failure_file.$$" && mv -f -- "$known_failure_file.$$" "$known_failure_file"; } 2>/dev/null; then
        rm -f -- "$known_failure_file.$$" 2>/dev/null || :
    fi
}
# The controller's checkout, as the checks locate it (two levels above the
# scenarios directory).
controller=$(cd "$scenarios/../.." && pwd)
# The gate's own helpers (scripts/pg-url.sh, which `toolchain` sources
# inside the sandbox): beside this script, which for a project that is not
# Spawn (Supply PA's gate/scenarios) is another checkout than the
# controller's. Bound back like the controller's scripts, or the probe of
# the test server reads nothing ("server: unreadable", 2026-11-09).
gate_scripts=$(cd "$(dirname "$0")/.." && pwd)

# $HOME in the sandbox is an empty tmpfs. Bound back read-only, one path per
# line: the Rust toolchain (rustup's proxies and toolchains), the install
# root of each tool in `home_tools` that lives under $HOME (with a symlink
# where PATH found it), and the controller's `scripts` and
# `web/node_modules`, which the checks use. Nothing else of $HOME is
# visible: not ~/.gitconfig, not ~/.claude.json.backup, not shell history.
home_tools="node npm npx herdr"
home_binds=""
home_links=""
under_home() {
    case "$1" in "$HOME"/*) return 0 ;; esac
    return 1
}
bind_home() {
    [ -e "$1" ] || return 0
    home_binds="$home_binds$1
"
}
bound() {
    old_ifs=$IFS
    IFS='
'
    for bound_root in $home_binds; do
        case "$1" in "$bound_root" | "$bound_root"/*)
            IFS=$old_ifs
            return 0
            ;;
        esac
    done
    IFS=$old_ifs
    return 1
}
under_home "$cargo_home/bin" && bind_home "$cargo_home/bin"
under_home "$rustup_home" && bind_home "$rustup_home"
for tool in $home_tools; do
    found=$(command -v "$tool" 2>/dev/null) || continue
    real=$(readlink -f "$found")
    under_home "$real" || continue
    root=$(dirname "$real")
    [ "$(basename "$root")" = bin ] && root=$(dirname "$root")
    # A plain file in ~/bin or ~/.local/bin: that file, not the directory
    # above it.
    case "$root" in "$HOME" | "$HOME/.local") root=$real ;; esac
    bound "$real" || bind_home "$root"
    if [ "$found" != "$real" ] && under_home "$found" && ! bound "$found"; then
        home_links="$home_links$real|$found
"
    fi
done
for path in "$controller/scripts" "$controller/web/node_modules"; do
    under_home "$path" && bind_home "$path"
done
if [ "$gate_scripts" != "$controller/scripts" ] && under_home "$gate_scripts"; then
    bind_home "$gate_scripts"
fi
# The owner's own read-only inputs for a tree that is not Spawn (a project's
# installed dependencies, which the sandbox cannot download): one absolute
# directory per line in `<scenarios-dir>/bind`, `#` comments. Only under
# $HOME (anything else outside the emptied directories is visible already),
# and a missing one stops the gate (exit 3) rather than judging without it.
if [ -f "$scenarios/bind" ]; then
    while IFS= read -r path || [ -n "$path" ]; do
        case "$path" in '' | '#'*) continue ;; esac
        case "$path" in
        /*) ;;
        *)
            echo "gate: $scenarios/bind: not an absolute path: $path" >&2
            exit 3
            ;;
        esac
        if [ ! -d "$path" ]; then
            echo "gate: $scenarios/bind: no directory $path" >&2
            exit 3
        fi
        under_home "$path" && ! bound "$path" && bind_home "$path"
    done <"$scenarios/bind"
fi

# The base cache must stay hidden: the sandbox puts a tmpfs over it, and a
# bind of a directory above it, made after that tmpfs, would show it again.
# Those binds: the scenarios, the task scenario, the allow-listed $HOME
# paths and the test database's socket directory (below). The tree under
# test and the base tree are fresh directories under $work.
cache_exposed() {
    for exposed in "$@"; do
        [ -n "$exposed" ] && [ -e "$exposed" ] || continue
        exposed=$(cd "$(dirname "$exposed")" && pwd -P)/$(basename "$exposed")
        case "$base_cache/" in "$exposed"/*)
            echo "gate: the base cache $base_cache lies under $exposed, which the sandbox shows" >&2
            return 0
            ;;
        esac
    done
    return 1
}

# The test database, reached over one Unix socket file: the sandbox has no
# network but its own loopback, and sees no other socket of the host (see
# "Unix sockets" below). The URL is read as libpq reads it
# (scripts/pg-url.sh, percent-decoded):
# - a socket directory (postgres://u:p@%2Fdir:5432/db, or ?host=/dir): the
#   one file <dir>/.s.PGSQL.<port> is the host source, bound in at the
#   fixed sandbox path /run/spawn-gate-db/.s.PGSQL.<port>, not the
#   directory, so a neighbour in it (another cluster's socket) stays out;
# - a TCP host (127.0.0.1, localhost, [::1], any name): the gate forwards a
#   socket of its own, $work/test-db/.s.PGSQL.<port>, to that host and port,
#   outside the sandbox (python3), and that forwarder socket is bound at the
#   same fixed sandbox path; the sandbox reaches that server and nothing
#   else of the network. The forwarded connection is plain: a server that
#   requires TLS (hostssl) refuses it.
# The fixed in-sandbox destination is what keeps the socket path under
# Linux's 107-byte sun_path limit when the host scratch is a deep gate
# spill (an L1 path can make $work/test-db/.s.PGSQL.5432 108+ bytes): the
# host source path only needs PATH_MAX for symlink/bind mounts, while every
# client inside the sandbox sees the ~32-byte /run/spawn-gate-db path.
# Inside, SPAWN_TEST_DATABASE_URL therefore always names
# postgres://u:p@%2Frun%2Fspawn-gate-db:<port>/db?<other parameters>,
# whatever form the owner gave. An unreadable URL or a missing socket is an
# infrastructure error (exit 3), not a verdict.
#
# A server of the gate's own (GitHub issue #6): with SPAWN_GATE_PG_IMAGE set
# (the test server's docker image, postgres:16-alpine), or SPAWN_GATE_PG_BIN
# (the directory of the host's programs of the test server's version,
# /usr/lib/postgresql/16/bin, on a host without docker), the gate starts a
# disposable PostgreSQL of those programs under its scratch and hands the
# sandbox its socket instead (scripts/rsi/gate-pg.sh), whatever
# SPAWN_TEST_DATABASE_URL says: postgres://postgres:<password>@%2Frun%2Fspawn-gate-db:5432/
# spawn_test, a superuser over a socket only the sandbox and the gate reach.
# Base results are taken on a clean server, and what candidate code leaves on
# it dies with the gate. It is sized for the scenarios that run at once
# (max_connections 100 + 50 per job). One that does not start is an
# infrastructure error (exit 3).
#
# Scenarios at once (see "Parallel runs" below): SPAWN_GATE_JOBS, a whole
# number from 1. `spawn integrate` always sets it, sharing the host's cores
# among the gates that can run at once and starting a gate only within
# them (crates/spawn-cli/src/gate/cpu.rs, Cpu; SPAWN_GATE_WORKER_CORES keeps
# cores for the workers). Run by hand without it: min(8, half the cores),
# or 1 on the shared test server (SPAWN_TEST_DATABASE_URL without a server
# of the gate's own), whose connections every agent's tests share.
# shellcheck source=scripts/pg-url.sh
. "$(dirname "$0")/../pg-url.sh"
# shellcheck source=scripts/rsi/gate-pg.sh
. "$(dirname "$0")/gate-pg.sh"
gate_jobs=${SPAWN_GATE_JOBS-}
if [ -z "$gate_jobs" ]; then
    if [ -n "${SPAWN_TEST_DATABASE_URL-}" ] && [ -z "$gate_pg" ]; then
        gate_jobs=1
    else
        gate_jobs=$(($(nproc 2>/dev/null || echo 2) / 2))
        [ "$gate_jobs" -le 8 ] || gate_jobs=8
        [ "$gate_jobs" -ge 1 ] || gate_jobs=1
    fi
fi
case "$gate_jobs" in
'' | *[!0-9]* | 0*)
    echo "gate: SPAWN_GATE_JOBS is a whole number from 1, not '$gate_jobs'" >&2
    exit 3
    ;;
esac
# A base-only run is a warm (the deploy's, the integrator's after a
# landing): one job, whatever SPAWN_GATE_JOBS says, so that every warm has
# the same footprint — at most one host scenario slot, claimed last ("Host
# scenario slots"), and one compiler job (below).
[ -z "$base_only" ] || gate_jobs=1
# The gate's build share: CARGO_BUILD_JOBS inside the sandbox for the
# build hook (`<scenarios-dir>/build`) and the test listing. Only a warm
# (`--base-only`) is pinned, to 1, so its build takes one core beside the
# gates it yields to; any other gate builds as before, with cargo's own
# default, unless the owner sets SPAWN_GATE_BUILD_JOBS (a gate's
# SPAWN_GATE_JOBS sizes its scenario runs, not its compiler: a lone gate
# building at that would build slower than it did). Unset, the variable is
# not passed at all, never passed empty. It is not in the base cache key: a
# -j changes how fast a tree builds, never what a scenario on it returns.
gate_build_jobs=${SPAWN_GATE_BUILD_JOBS-}
if [ -n "$gate_build_jobs" ]; then
    case "$gate_build_jobs" in
    *[!0-9]* | 0*)
        echo "gate: SPAWN_GATE_BUILD_JOBS is a whole number from 1, not '$gate_build_jobs'" >&2
        exit 3
        ;;
    esac
fi
[ -z "$base_only" ] || gate_build_jobs=1
# Whose candidate it is ("Three classes of a failing regression"): the
# owner's own with SPAWN_GATE_OWNER_CANDIDATE=1, else a task's.
owner_candidate=""
case "${SPAWN_GATE_OWNER_CANDIDATE-}" in
'' | 0) ;;
1) owner_candidate=1 ;;
*)
    echo "gate: SPAWN_GATE_OWNER_CANDIDATE is 0 or 1, not '$SPAWN_GATE_OWNER_CANDIDATE'" >&2
    exit 3
    ;;
esac
# Whether a regression's result may be taken from the base ("Results reused
# from the base"): unless SPAWN_GATE_REUSE=0.
gate_reuse=${SPAWN_GATE_REUSE-}
case "$gate_reuse" in
'' | 1) gate_reuse=1 ;;
0) ;;
*)
    echo "gate: SPAWN_GATE_REUSE is 0 or 1, not '$gate_reuse'" >&2
    exit 3
    ;;
esac
# The host's scenario budget (see "Host scenario slots"): SPAWN_GATE_HOST_JOBS,
# else the value every gate is given (SPAWN_GATE_JOBS) when the owner set
# it, else the same default one gate takes. Without flock, or a writable
# slot directory, it becomes 0 — no budget, said below.
# The host's budget comes, in this order, from a file the host states
# (`$HOME/.cache/spawn/gate-slots/host_jobs`: the deploy writes it from the
# integrator's gate environment, the owner may edit it), then
# SPAWN_GATE_HOST_JOBS, then the value every gate is given (SPAWN_GATE_JOBS),
# then the hand-run default. The file wins precisely so a hand-run shell
# cannot raise (or lower) the host's cap by carrying another value; the gate
# only reads it, so no gate that runs first can decide it for the others.
slot_dir=$HOME/.cache/spawn/gate-slots
slot_stated=""
if [ -f "$slot_dir/host_jobs" ]; then
    slot_stated=$(tr -d ' \t\n' <"$slot_dir/host_jobs" 2>/dev/null || true)
    case "$slot_stated" in
    '' | *[!0-9]* | 0*)
        echo "gate: $slot_dir/host_jobs is not a whole number from 1: '$slot_stated'" >&2
        exit 3
        ;;
    esac
fi
if [ -n "$slot_stated" ]; then
    gate_slots=$slot_stated
else
    gate_slots=${SPAWN_GATE_HOST_JOBS-}
    if [ -z "$gate_slots" ]; then
        if [ -n "${SPAWN_GATE_JOBS-}" ]; then
            gate_slots=$gate_jobs
        else
            gate_slots=$(($(nproc 2>/dev/null || echo 2) / 2))
            [ "$gate_slots" -le 8 ] || gate_slots=8
            [ "$gate_slots" -ge 1 ] || gate_slots=1
        fi
    fi
fi
case "$gate_slots" in
'' | *[!0-9]* | 0*)
    echo "gate: SPAWN_GATE_HOST_JOBS is a whole number from 1, not '$gate_slots'" >&2
    exit 3
    ;;
esac
# How long one run may wait for a slot before the gate says it has no room
# (exit 5): SPAWN_GATE_SLOT_WAIT_SECS, default 30 minutes. Below the
# integrator's gate wall clock (SPAWN_GATE_WALL_CLOCK_MINUTES, default 120),
# which the gate cannot read, and said in the output when it is reached.
slot_wait=${SPAWN_GATE_SLOT_WAIT_SECS-}
if [ -z "$slot_wait" ]; then
    slot_wait=1800
else
    case "$slot_wait" in
    '' | *[!0-9]* | 0*)
        echo "gate: SPAWN_GATE_SLOT_WAIT_SECS is a whole number of seconds from 1, not '$slot_wait'" >&2
        exit 3
        ;;
    esac
fi
# Who claims first (see "Host scenario slots"): a warm (`--base-only`) is
# `low`, every other gate `normal`; SPAWN_GATE_SLOT_PRIORITY says otherwise
# (the suite, an owner's hand-run warm that should not wait).
slot_priority=${SPAWN_GATE_SLOT_PRIORITY-}
if [ -z "$slot_priority" ]; then
    if [ -n "$base_only" ]; then slot_priority=low; else slot_priority=normal; fi
fi
case "$slot_priority" in
normal | low) ;;
*)
    echo "gate: SPAWN_GATE_SLOT_PRIORITY is normal or low, not '$slot_priority'" >&2
    exit 3
    ;;
esac
# The slots themselves: files this host's gates lock one at a time, under
# $HOME (0700), so the integrator's gate, an owner's hand-run gate and the
# deploy's warm-up all find the same ones — with no variable to set, and
# whatever XDG_CACHE_HOME a hand-run shell carries. (test-gate.sh gives its
# runs a HOME of their own, so its gates stay out of the host's budget.)
# Outside the sandbox: no scenario can see or take a lock, and the kernel
# drops a held one when its fd closes, a kill included.
slot_held="" slot_kept=""
if command -v flock >/dev/null 2>&1; then
    if mkdir -p "$slot_dir" 2>/dev/null && chmod 700 "$slot_dir" 2>/dev/null; then
        slot_i=1
        while [ "$slot_i" -le "$gate_slots" ]; do
            if ! (umask 077 && : >>"$slot_dir/slot.$slot_i") 2>/dev/null; then
                gate_slots=0
                break
            fi
            slot_i=$((slot_i + 1))
        done
        # The demand lock beside the slots (see "Host scenario slots"):
        # without it no priority, every claimant as before.
        if [ "$gate_slots" -gt 0 ] && ! (umask 077 && : >>"$slot_dir/demand") 2>/dev/null; then
            slot_priority=normal
        fi
    else
        gate_slots=0
    fi
else
    gate_slots=0
fi
if [ "$gate_slots" = 0 ]; then
    echo "| host scenario slots: none (no flock, or $slot_dir cannot be written): each gate runs its own SPAWN_GATE_JOBS"
else
    if [ -z "$slot_stated" ]; then
        echo "| host scenario slots: no $slot_dir/host_jobs file: $gate_slots from SPAWN_GATE_HOST_JOBS or the default, so a gate started with a larger value can exceed this cap"
    fi
    echo "| host scenario slots: $gate_slots (every gate on this host takes one per scenario run)"
    [ "$slot_priority" = normal ] ||
        echo "| host scenario slots: claimed last (a warm: a slot only when no gate is waiting for one)"
fi
# Why a run waits, as its lines say it.
if [ "$slot_priority" = normal ]; then
    slot_busy="all $gate_slots taken, shared by every gate on this host"
else
    slot_busy="claimed last: all $gate_slots taken, or a gate is waiting for one"
fi
# Whatever the gate started dies with it: its scenario runs, the private
# server, the forwarder (below). A SIGKILL leaves none either: each runs
# under bubblewrap's --die-with-parent or the parent-death signal.
jobs_dir=$work/jobs
jobs_stop_all() {
    for stop_job in "$jobs_dir"/*/; do
        if [ -d "$stop_job" ]; then job_stop "${stop_job%/}"; fi
    done
}
# job_stop <job>: a scenario run of the gate's that is no longer needed. Its
# subshell first (so it starts nothing more and writes no cache entry), then
# the subshell bubblewrap is the child of, which ends the sandbox.
job_stop() {
    [ ! -e "$1/result" ] || return 0
    for stop_pid in job.pid pid; do
        [ ! -s "$1/$stop_pid" ] || kill -KILL "$(cat "$1/$stop_pid" 2>/dev/null)" 2>/dev/null || :
    done
    : >"$1/stopped" 2>/dev/null || :
}
db_forwarder=""
# In the EXIT trap, under `set -e`: nothing here may fail, or the gate ends
# with that status instead of its own.
gate_stop_children() {
    if [ -d "$jobs_dir" ]; then jobs_stop_all || :; fi
    if [ -n "$db_forwarder" ]; then kill "$db_forwarder" 2>/dev/null || :; fi
    gate_pg_stop || :
}
# The scratch, last. A run stopped early may still be ending, its /tmp (a
# directory under $work, see sandbox) not yet still: one more try a second
# later, and what is left is spawn-maintenance's (scratch older than a day).
# Never a failure here, which would replace the gate's status.
gate_remove_work() {
    chmod -R u+w "$work" 2>/dev/null || :
    rm -rf "$work" 2>/dev/null && return 0
    sleep 1
    chmod -R u+w "$work" 2>/dev/null || :
    rm -rf "$work" 2>/dev/null || :
}
# One-shot shutdown for BOTH the EXIT trap (a normal `exit` from a verdict or
# the end of the script) and the HUP/INT/TERM traps (a kill of the gate).
# Every step is failure-guarded so the trap never changes the gate's status.
#
# Issue #533 (the killed-candidate test race under dash, /bin/sh -> dash
# 0.5.10): the signal traps used to be only `exit 129/130/143`, chaining into
# this EXIT trap while the signal was still being delivered around the
# run_jobs poll's `sleep`. Under dash that chained EXIT trap can be cut
# short inside `gate_times` (the xtrace stops mid-`phase_time`), so a gate
# killed in its candidate phase printed no `| gate time:` / `| candidate runs:`
# line and left its scratch and job children behind; the test's assertions
# then failed flakily (deterministically in a tight poll window). Running the
# same reporting and cleanup DIRECTLY from the signal handler is reliable,
# and the one-shot guard plus `trap -` make the EXIT and signal paths
# idempotent. The early setup-phase signal traps above keep the simple
# `exit <n>` chain until this full handler is installed.
gate_shutdown_done=""
gate_shutdown() {
    [ -z "$gate_shutdown_done" ] || return 0
    gate_shutdown_done=1
    # Issue #533: do NOT `trap - HUP INT TERM` here. Restoring the default
    # disposition lets a SECOND signal (the double-SIGTERM race: TERM then
    # ~50ms later TERM while cleanup still runs) kill the shell mid-cleanup,
    # truncating `gate_times` and leaving children/scratch behind. Ignore the
    # terminal signals for the duration of cleanup so repeated signals are
    # absorbed; drop only the EXIT trap so the handler's own `exit 129/130/143`
    # (or the EXIT path's natural status) is preserved without re-entering.
    trap '' HUP INT TERM 2>/dev/null || :
    trap - EXIT 2>/dev/null || :
    # A terminal no-room fact already printed its JSON as the gate's last
    # stdout line (emit_no_room sets no_room_emitted). Do not append the
    # aborted-stage line and gate-time summary after it: the integrator's
    # stdout fallback (crates/spawn-cli/src/gate/once.rs reads the last
    # nonempty line when the verdict file is unreadable) would otherwise parse
    # a timing line instead of the fact. Children and scratch are still
    # reaped/removed below.
    if [ -z "${no_room_emitted-}" ]; then
        stage_close aborted || :
        gate_times || :
    fi
    gate_stop_children || :
    gate_remove_work || :
}
trap gate_shutdown EXIT
trap 'gate_shutdown; exit 129' HUP
trap 'gate_shutdown; exit 130' INT
trap 'gate_shutdown; exit 143' TERM
db_socket=""
sandbox_db_socket=""
db_forward=""
sandbox_db_url=""
# Fixed short location of the test database socket INSIDE every scenario
# sandbox. The host source socket stays at $db_socket (a deep gate scratch
# such as an L1 spill can make $work/test-db/.s.PGSQL.<port> 108+ bytes,
# past Linux's 107-byte sun_path), but it is bound onto this constant path
# under the sandbox's private `--tmpfs /run` and the URL names this
# directory, so the in-sandbox socket path is always ~32 bytes regardless of
# the host TMPDIR or the gate job's path depth.
#
# These stay EMPTY in a run with no test database (neither
# SPAWN_TEST_DATABASE_URL nor a gate-owned SPAWN_GATE_PG_BIN/IMAGE): the
# socket scan must then neither skip /run/spawn-gate-db/.s.PGSQL.<port> nor
# add that directory to the paths the sandbox needs, so a host socket at that
# path is masked like any other. They are assigned only by the database setup
# branches below, exactly when $db_socket names the one authorized socket
# this gate binds into the sandbox.
sandbox_db_dir=""
db_port=5432
sandbox_db_mount=""
# start_server <dir> <tree>: the gate's own server, its files in <dir>;
# <tree> is which start: `gate`, the first, before anything of either tree,
# or `candidate`, the candidate phase's fresh one. Programs or a template
# that cannot be prepared are the owner's configuration: exit 3, as before.
# A server that does not come up is the host's: no verdict, the fact
# `test_server_never_started` (exit 6, `host_fault`), with the server's
# first FATAL line or the gate's own word, retried after a backoff and
# never counted toward the task. The suite's seam,
# SPAWN_GATE_TEST_PG_FAIL=<tree>, gives that start one setting no server
# knows, so it fails as a real server does.
start_server() {
    start_option=""
    [ "${SPAWN_GATE_TEST_PG_FAIL-}" != "$2" ] || start_option=spawn_gate_test_no_such_setting=1
    start_rc=0
    gate_pg_start "$1" "$gate_jobs" "$start_option" || start_rc=$?
    [ "$start_rc" -eq 0 ] && return 0
    [ "$start_rc" -eq 2 ] || exit 3
    start_said=$(sed -n -E 's/^.*(FATAL|PANIC):/\1:/p' "$1/server.log" 2>/dev/null | head -n 1 | cut -c1-300) ||
        start_said=""
    # Or what kept it from starting at all (gate-pg.sh: its copy of the
    # template).
    [ -n "$start_said" ] || start_said=$(head -n 1 "$1/start.said" 2>/dev/null | cut -c1-300) || start_said=""
    case "$2" in
    gate) start_what="the gate's test server" ;;
    *) start_what="the candidate phase's fresh test server" ;;
    esac
    host_fault "test server" "test server" "never started" \
        "$start_what did not start${start_said:+: $start_said}: a host fault, not a verdict on the candidate" \
        test_server_never_started "$2"
}
if [ -n "$gate_pg" ]; then
    start_server "$work/pg" gate
    # A link of the gate's to the socket the server made at start: the
    # server cannot change what it names (scripts/rsi/gate-pg.sh).
    mkdir -m 700 "$work/test-db"
    db_port=5432
    db_socket=$work/test-db/.s.PGSQL.$db_port
    if ! ln -P "$gate_pg_socket" "$db_socket" || [ ! -S "$db_socket" ]; then
        echo "gate: cannot link the private test server's socket into $work/test-db" >&2
        exit 3
    fi
    # This gate owns and binds the authorized DB socket: the fixed short
    # in-sandbox relocation is now in force for the scan exemption and bind.
    sandbox_db_dir=/run/spawn-gate-db
    sandbox_db_mount=$sandbox_db_dir/.s.PGSQL.$db_port
    sandbox_db_url="postgres://postgres:$gate_pg_password@$(pg_url_encode_host "$sandbox_db_dir"):$db_port/spawn_test"
    echo "| test database: a server of the gate's own, $gate_pg" \
        "($(printf '%s' "$gate_pg_id" | cut -c1-12)), up in $gate_pg_ms ms," \
        "max_connections $((100 + 50 * gate_jobs)); scenarios at once: $gate_jobs"
    (umask 077 && printf '%s\0' --setenv SPAWN_TEST_DATABASE_URL "$sandbox_db_url" \
        >"$work/sandbox-db-args")
elif [ -n "${SPAWN_TEST_DATABASE_URL-}" ]; then
    if ! pg_url_parse "$SPAWN_TEST_DATABASE_URL"; then
        echo "gate: SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL" >&2
        exit 3
    fi
    case "$pg_url_host" in
    /*)
        db_port=$pg_url_port
        db_socket=$pg_url_host/.s.PGSQL.$db_port
        if [ ! -S "$db_socket" ]; then
            echo "gate: no test database socket at $db_socket" >&2
            exit 3
        fi
        db_socket=$(cd "$pg_url_host" && pwd -P)/.s.PGSQL.$db_port
        ;;
    "")
        echo "gate: SPAWN_TEST_DATABASE_URL names no host; name the socket directory or the address" >&2
        exit 3
        ;;
    *)
        command -v python3 >/dev/null 2>&1 || {
            echo "gate: a TCP test database URL needs python3 to forward it into the sandbox" >&2
            exit 3
        }
        db_port=$pg_url_port
        mkdir -m 700 "$work/test-db"
        db_socket=$work/test-db/.s.PGSQL.$db_port
        db_forward="$pg_url_host $pg_url_port"
        ;;
    esac
    # Inside the sandbox the socket is always at the fixed short
    # $sandbox_db_mount (see the constants above), whatever the host source
    # path's depth or the URL's original host form. This branch is the only
    # other place a database is configured, so the relocation constants are
    # assigned here for both external Unix-socket and TCP-forward URLs.
    sandbox_db_dir=/run/spawn-gate-db
    sandbox_db_mount=$sandbox_db_dir/.s.PGSQL.$db_port
    sandbox_db_url="$pg_url_scheme://${pg_url_userinfo:+$pg_url_userinfo@}$(pg_url_encode_host \
        "$sandbox_db_dir"):$db_port/$(pg_url_encode_component "$pg_url_database")"
    [ -z "$pg_url_options" ] || sandbox_db_url="$sandbox_db_url?$pg_url_options"
    # The URL holds the test database's password: bwrap reads it from a file
    # only this uid can read (--args), never from its command line, which
    # every local user sees in ps.
    (umask 077 && printf '%s\0' --setenv SPAWN_TEST_DATABASE_URL "$sandbox_db_url" \
        >"$work/sandbox-db-args")
fi

# The forwarder of a TCP test database: a Unix socket in $work/test-db that
# relays each connection to the test server's host and port. It dies with
# the gate (the EXIT trap, and the parent-death signal if the gate is
# killed).
if [ -n "$db_forward" ]; then
    cat >"$work/test-db-forward.py" <<'EOF'
import ctypes, os, socket, sys, threading
ctypes.CDLL(None).prctl(1, 15)  # PR_SET_PDEATHSIG: SIGTERM when the gate dies
path, host, port = sys.argv[1], sys.argv[2], int(sys.argv[3])
# AF_UNIX sun_path is capped at 107 bytes. The gate scratch can sit under a
# deep TMPDIR (an L1 spill makes the full $work/test-db/.s.PGSQL.<port> path
# 108+ bytes), so binding the full path here exits before bwrap starts. Split
# off the parent, chdir into it and bind only the basename (the relative
# .s.PGSQL.<port> name is ~14 bytes and immune to any directory depth).
# gate.sh still stats the full host path (PATH_MAX) and binds that socket at
# the fixed short /run/spawn-gate-db mount inside the sandbox.
parent, name = os.path.split(path)
if parent:
    os.chdir(parent)
listener = socket.socket(socket.AF_UNIX)
listener.bind(name)
listener.listen(256)

def pump(source, sink):
    try:
        while True:
            data = source.recv(65536)
            if not data:
                break
            sink.sendall(data)
    except OSError:
        pass
    for end in (source, sink):
        try:
            end.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass

def relay(client):
    try:
        upstream = socket.create_connection((host, port), 10)
    except OSError:
        client.close()
        return
    upstream.settimeout(None)
    back = threading.Thread(target=pump, args=(upstream, client), daemon=True)
    back.start()
    pump(client, upstream)
    back.join()
    client.close()
    upstream.close()

while True:
    client, _ = listener.accept()
    threading.Thread(target=relay, args=(client,), daemon=True).start()
EOF
    # shellcheck disable=SC2086 # host and port
    python3 "$work/test-db-forward.py" "$db_socket" $db_forward </dev/null >/dev/null 2>"$work/test-db-forward.log" &
    db_forwarder=$!
    waited=0
    while [ ! -S "$db_socket" ]; do
        if ! kill -0 "$db_forwarder" 2>/dev/null || [ "$waited" -ge 100 ]; then
            echo "gate: the test database forwarder did not start:" >&2
            cat "$work/test-db-forward.log" >&2
            exit 3
        fi
        sleep 0.1
        waited=$((waited + 1))
    done
fi

old_ifs=$IFS
IFS='
'
# shellcheck disable=SC2086 # one path per line
if cache_exposed "$scenarios" "$scenario" "$db_socket" $home_binds; then
    IFS=$old_ifs
    exit 3
fi
IFS=$old_ifs

# PATH directories outside $HOME under the directories the sandbox empties
# (a toolchain in /run/current-system): bound back read-only, one per line.
hidden_path_dirs=""
old_ifs=$IFS
IFS=:
for path in $PATH; do
    [ -d "$path" ] || continue
    # $HOME has its own allow-list (home_binds).
    under_home "$path" && continue
    case "$path" in
    /tmp/* | /run/* | /var/run/* | /var/tmp/*) ;;
    *)
        case "${TMPDIR:-/tmp}" in / | /tmp | /tmp/) continue ;; esac
        case "$path" in "${TMPDIR%/}"/*) ;; *) continue ;; esac
        ;;
    esac
    hidden_path_dirs="$hidden_path_dirs$path
"
done
IFS=$old_ifs
socket_masks=""

# sandbox <tree> <command...>: run a command inside the tree, in bwrap.
#
# Unix sockets. A read-only bind does not stop connect() on a socket, so
# every directory where the host keeps them is an empty tmpfs inside: /tmp,
# /run (with /var/run, the user's runtime directory /run/user/<uid>, the
# docker, podman and containerd sockets, the system bus, /run/postgresql,
# ssh and gpg agents), /var/tmp, the host's TMPDIR and $HOME. /dev is a
# fresh one (no /dev/log), and the network namespace is new, which also
# hides the host's abstract sockets (@/tmp/.X11-unix/X0 and the like). Bound
# back: the PATH directories under those, the allow-listed $HOME paths, and
# the test database's one socket file. Whatever other socket the host still
# shows is found by a scan inside the sandbox before any candidate code
# runs (`socket_masks` below), and hidden too.
#
# /tmp is a fresh, empty directory on the gate's own disk (under $work), not
# a tmpfs. A tmpfs is sized by the host's memory (half of it), so a scenario
# that measures the room in its TMPDIR, a nested integrator's floor
# (SPAWN_GATE_MIN_FREE_GB, default 10), was judged by how much memory the
# host has: on a 17 GB host it saw 8.8 GiB and scenario 014 aborted every
# gate. What the tests write there took the host's memory besides. The
# directory is removed when the command ends, and with $work at the gate's
# exit.
sandbox_once() {
    tree=$1
    shift
    count=$#
    sandbox_tmp=$(mktemp -d "$work/sandbox-tmp.XXXXXX")
    sandbox_masked=""
    # The host has already resolved, hashed, and privately pinned this exact
    # release binary. Validate it here; after every masking mount below, expose
    # it at a fixed /tmp path and restore only SPAWN_GATE_BIN after clearenv. In
    # particular check-test-gate.sh never needs a cache or network access inside
    # the offline sandbox, even when the host TMPDIR is below HOME.
    sandbox_gate_bin=${SPAWN_GATE_BIN-}
    set -- "$@" bwrap --ro-bind / / --dev /dev --proc /proc --bind "$sandbox_tmp" /tmp --tmpfs /run \
        --unshare-pid --unshare-net --die-with-parent --new-session
    if [ -d /var/run ] && [ ! -L /var/run ]; then set -- "$@" --tmpfs /var/run; fi
    if [ -d /var/tmp ] && [ ! -L /var/tmp ]; then set -- "$@" --tmpfs /var/tmp; fi
    for name in credentials credentials.toml; do
        [ -e "$cargo_home/$name" ] && set -- "$@" --ro-bind /dev/null "$cargo_home/$name"
    done
    # The host's TMPDIR when it is not /tmp, the gate's own files and the
    # integrator's verdict directory, wherever TMPDIR put them.
    case "${TMPDIR:-/tmp}" in
    / | /tmp | /tmp/) ;;
    *) [ -d "$TMPDIR" ] && set -- "$@" --tmpfs "$TMPDIR" ;;
    esac
    set -- "$@" --tmpfs "$work" --tmpfs "$base_cache"
    if [ -n "$sandbox_gate_bin" ]; then
        case "$sandbox_gate_bin" in
        /*) ;;
        *)
            echo "gate: refusing a relative host gate pin in the sandbox: $sandbox_gate_bin" >&2
            return 3
            ;;
        esac
        [ ! -L "$sandbox_gate_bin" ] && [ -f "$sandbox_gate_bin" ] && [ -x "$sandbox_gate_bin" ] || {
            echo "gate: host gate pin is not a regular non-symlink executable: $sandbox_gate_bin" >&2
            return 3
        }
    fi
    [ ! -d "${solved_base-}" ] || set -- "$@" --tmpfs "$solved_base"
    if [ -n "${SPAWN_GATE_VERDICT-}" ]; then
        verdict_dir=$(dirname "$SPAWN_GATE_VERDICT")
        # Under an integrator's judgings (gate v2 step 2:
        # <root>/judgings/<id>/<private>/verdict) every judging is hidden,
        # the other gates' with their environment files as well as this
        # one's; elsewhere, the verdict's own directory.
        judgings=$(dirname "$(dirname "$verdict_dir")")
        case $judgings in
        */judgings) set -- "$@" --tmpfs "$judgings" ;;
        *) set -- "$@" --tmpfs "$verdict_dir" ;;
        esac
    fi
    set -- "$@" --tmpfs "$HOME"
    old_ifs=$IFS
    IFS='
'
    for path in $hidden_path_dirs; do
        set -- "$@" --ro-bind "$path" "$path"
    done
    for path in $home_binds; do
        set -- "$@" --ro-bind "$path" "$path"
    done
    for link in $home_links; do
        set -- "$@" --symlink "${link%%|*}" "${link#*|}"
    done
    IFS=$old_ifs
    set -- "$@" --ro-bind "$scenarios" "$scenarios"
    [ -n "$scenario" ] && set -- "$@" --ro-bind "$scenario" "$scenario"
    # The socket of the gate's server, or of the one a solo/late base run
    # gives ($sandbox_db_socket), is bound at the one fixed short path the
    # sandbox's URL names ($sandbox_db_mount, under the private --tmpfs /run
    # from the bwrap base args above). The host source may be a deep
    # $work/test-db path whose own length exceeds sun_path's 107 bytes;
    # bind/mount and the source path only need PATH_MAX, while every client
    # inside the sandbox sees the ~32-byte canonical path. `--dir` creates
    # the parent under that tmpfs before the socket bind.
    if [ -n "$db_socket" ]; then
        set -- "$@" --dir "$sandbox_db_dir" \
            --ro-bind "${sandbox_db_socket:-$db_socket}" "$sandbox_db_mount"
    fi
    if [ "$tree" != "$work/baseline" ] && [ -d "$work/baseline" ]; then
        set -- "$@" --ro-bind "$work/baseline" "$work/baseline"
    fi
    set -- "$@" --bind "$tree" "$tree"
    # Git: the gate's config, not the owner's (signing keys, credential
    # helpers).
    set -- "$@" --ro-bind "$work/gitconfig" /tmp/gitconfig
    set -- "$@" --ro-bind "$work/empty-locations.py" /tmp/empty-locations.py
    # Cargo: a private home over the real caches, read-only, offline. Not
    # the owner's cargo config (`config`, `config.toml`): it may name a
    # compiler cache as rustc-wrapper (kache), which inside would only start
    # a private daemon in the empty $HOME and leave its files in TMPDIR for
    # the scenarios to judge (054, 2026-11-11), with no hit from the
    # owner's cache, which the sandbox never sees (scripts/sandbox.sh's rule).
    set -- "$@" --dir /tmp/cargo-home
    for name in registry git; do
        [ -e "$cargo_home/$name" ] && set -- "$@" --ro-bind "$cargo_home/$name" "/tmp/cargo-home/$name"
    done
    # Last, so no bind above shows them again: the sockets the scan found.
    # One whose directory or file is gone since (a host process's temporary
    # directory) is skipped: bwrap cannot mount over what is not there, and
    # failing every later command would misjudge the candidate.
    old_ifs=$IFS
    IFS='
'
    for mask in $socket_masks; do
        case "$mask" in
        "directory "*)
            if [ -d "${mask#directory }" ]; then
                set -- "$@" --tmpfs "${mask#directory }"
                sandbox_masked="$sandbox_masked${mask#directory }
"
            fi
            ;;
        "file "*)
            if [ -e "${mask#file }" ]; then
                set -- "$@" --ro-bind /dev/null "${mask#file }"
                sandbox_masked="$sandbox_masked${mask#file }
"
            fi
            ;;
        esac
    done
    IFS=$old_ifs
    # Publish the host-verified pin only after HOME, TMPDIR, work, and every
    # socket mask. A fixed sandbox-local destination cannot be hidden by a host
    # pin whose TMPDIR happens to live below HOME or another masked directory.
    if [ -n "$sandbox_gate_bin" ]; then
        set -- "$@" --dir /tmp/spawn-gate-pin \
            --ro-bind "$sandbox_gate_bin" /tmp/spawn-gate-pin/spawn-gate
    fi
    set -- "$@" --clearenv --setenv HOME "$HOME" --setenv PATH "$PATH" --setenv TMPDIR /tmp \
        --setenv CARGO_HOME /tmp/cargo-home --setenv CARGO_NET_OFFLINE true \
        --setenv npm_config_cache /tmp/npm-cache \
        --setenv GIT_CONFIG_GLOBAL /tmp/gitconfig \
        --setenv SPAWN_GATE_SANDBOX 1 --setenv SPAWN_ARCHIVE_LOCATIONS_TOOL /tmp/empty-locations.py
    # LANG and RUSTUP_HOME as they are; a tree's deps store (SUPPLY_PA_DEPS)
    # as the integrator names it, so `build` and the scenarios read the tree
    # the owner installed rather than the default under $HOME.
    for name in LANG RUSTUP_HOME SUPPLY_PA_DEPS; do
        eval "value=\${$name-}"
        [ -n "$value" ] && set -- "$@" --setenv "$name" "$value"
    done
    if [ -n "${SPAWN_GATE_IMPACTED_CRATES-}" ] && [ "$tree" = "$work/candidate" ] &&
        [ -z "${SPAWN_GATE_RED_UNSOLVED-}" ] && [ -z "${SPAWN_GATE_BASE_CHECK-}" ]; then
        set -- "$@" --setenv SPAWN_GATE_IMPACTED_CRATES "$SPAWN_GATE_IMPACTED_CRATES"
    fi
    [ -z "$sandbox_gate_bin" ] || set -- "$@" --setenv SPAWN_GATE_BIN /tmp/spawn-gate-pin/spawn-gate
    [ -n "$sandbox_db_url" ] && set -- "$@" --args 9
    set -- "$@" --chdir "$tree" --
    # Inside, before the command: one byte on fd 4 says it started (bwrap's
    # setup is done), and the caller's stderr comes back from fd 3, so the
    # command writes where it always did and bwrap's own messages stay apart
    # (see `sandbox` below). The command sees neither descriptor.
    # shellcheck disable=SC2016 # expanded inside the sandbox
    set -- "$@" sh -c 'printf s >&4; exec 4>&- 2>&3 3>&-; exec "$@"' sandbox-start
    # The command was given first: move it after the options.
    while [ "$count" -gt 0 ]; do
        set -- "$@" "$1"
        shift
        count=$((count - 1))
    done
    sandbox_status=0
    sandbox_started=""
    sandbox_said=""
    : >"$sandbox_tmp.started"
    # The suite's seam (SPAWN_GATE_TEST_HOLD): the build hook's first
    # sandbox with masks waits here, between the check above and bwrap's
    # mount, until the suite has removed what it wanted gone.
    if [ -n "${SPAWN_GATE_TEST_HOLD-}" ] && [ -e "$SPAWN_GATE_TEST_HOLD" ] &&
        [ -n "$sandbox_masked" ] && [ -n "${sandbox_hold_here-}" ]; then
        printf '%s\n' "$tree" >"$SPAWN_GATE_TEST_HOLD.held"
        sandbox_held=0
        while [ -e "$SPAWN_GATE_TEST_HOLD" ] && [ "$sandbox_held" -lt 600 ]; do
            sleep 0.1
            sandbox_held=$((sandbox_held + 1))
        done
    fi
    if [ -n "$sandbox_db_url" ]; then
        "$@" </dev/null 9<"$work/sandbox-db-args" 3>&2 2>"$sandbox_tmp.bwrap" 4>"$sandbox_tmp.started" ||
            sandbox_status=$?
    else
        "$@" </dev/null 3>&2 2>"$sandbox_tmp.bwrap" 4>"$sandbox_tmp.started" || sandbox_status=$?
    fi
    [ ! -s "$sandbox_tmp.started" ] || sandbox_started=1
    if [ -s "$sandbox_tmp.bwrap" ]; then
        sandbox_said=$(cat "$sandbox_tmp.bwrap")
        # Nothing bwrap said is lost: the caller's stderr gets it, as before.
        cat "$sandbox_tmp.bwrap" >&2
    fi
    rm -f "$sandbox_tmp.started" "$sandbox_tmp.bwrap"
    chmod -R u+w "$sandbox_tmp" 2>/dev/null || true
    rm -rf "$sandbox_tmp"
    return "$sandbox_status"
}

# sandbox <tree> <command...>: `sandbox_once`, started once more when the
# first one never ran the command because a path it was to mask changed
# between the check and bwrap's mount (a host process's temporary socket
# directory, removed in those milliseconds, or replaced by a regular file):
# bwrap's own message names that path, and the path is gone now or is a
# regular file. A regular file holds no socket, so leaving it unmasked shows
# nothing that a path gone would not; and candidate code can neither remove
# a host path nor put a file there (the host is read-only in the sandbox).
# Only then: any other failure of bwrap's (the path still a directory, a
# symlink, a socket, a FIFO), or of the command, is the result as it is.
# The second start checks the masks again, so it skips the path. The retry
# is said on stderr (the command's log) and in the gate's own output
# (`gate_times`), so a host race is never silent, nor a verdict on the
# candidate. A gate's masks come from a scan of every socket the host shows
# it, other gates' and suites' scratch under /data/tmp too, so this race
# is with unrelated host activity (2026-11-09: rev-b's suite case 3d' put a
# file where its socket directory was, and a gate of rev-f's suite that had
# scanned it failed to start its sandbox).
sandbox() {
    sandbox_rc=0
    sandbox_once "$@" || sandbox_rc=$?
    [ "$sandbox_rc" -ne 0 ] && [ -z "$sandbox_started" ] || return "$sandbox_rc"
    if sandbox_retry "$@"; then sandbox_rc=0; else sandbox_rc=$?; fi
    # Still never started: bwrap's status is no answer of the command's,
    # whatever the caller would make of it. The fact goes to the note
    # (sandbox_never), which the gate reads before any verdict or cache
    # entry ("A sandbox that never started its command").
    [ -n "$sandbox_started" ] || sandbox_never "$@"
    return "$sandbox_rc"
}
# sandbox_retry <tree> <command...>: the F-race's one more start (above);
# returns the first run's status when it does not apply.
sandbox_retry() {
    sandbox_gone=""
    sandbox_ifs=$IFS
    IFS='
'
    for sandbox_path in $sandbox_masked; do
        case "$sandbox_said" in
        *"$sandbox_path"*)
            if [ ! -e "$sandbox_path" ] && [ ! -L "$sandbox_path" ]; then
                sandbox_gone=$sandbox_path sandbox_became="went away"
                break
            fi
            if [ -f "$sandbox_path" ] && [ ! -L "$sandbox_path" ]; then
                sandbox_gone=$sandbox_path sandbox_became="became a regular file"
                break
            fi
            ;;
        esac
    done
    IFS=$sandbox_ifs
    [ -n "$sandbox_gone" ] || return "$sandbox_rc"
    sandbox_line="sandbox: $sandbox_gone $sandbox_became between the mask check and bwrap's mount (bwrap: $(printf '%s\n' "$sandbox_said" | head -n 1)); started again without it"
    echo "$sandbox_line" >&2
    printf '%s\n' "$sandbox_line" >>"$work/sandbox-retries" 2>/dev/null || :
    sandbox_once "$@"
}

# A sandbox that never started its command. bwrap failing before the
# command ran (its start byte never came: sandbox_once) is no answer of the
# command's, yet its status reads like one: 1 is "unsolved" on the base (and,
# twice, a cached `unsolved` every later gate on that base believes), "does
# not build" or "manifests do not parse" on the candidate, a regression of a
# check; and the socket scan's empty list masks nothing. So every such start
# is noted (sandbox_never: `<tree>|<what>|<line>` in $sandbox_note, the
# gate's own note, or a job's: job_run), and the gate reads the note before
# it states anything: verdict() and the job printers turn it into the fact
# (sandbox_fault), a never-started run writes no cache entry (base_job),
# and the socket scan and the toolchain probe stop the gate at once.
#
# The fact is a host fault (exit 6, `on` `sandbox`, evidence
# `sandbox_never_started`), not `cannot_judge`: that is a scenario's own
# statement, cached; a bwrap failure is the harness's and usually passes.
# One exception: a candidate's tree bwrap will not start in while the
# base's starts (a symlink where the sandbox binds, a path its mounts trip
# on) is the candidate's doing, so that is a rejection quoting bwrap, else
# a candidate could make itself unjudgeable.
sandbox_note=""
# sandbox_started is reset to "" inside sandbox_once on every full start, but
# the pin-validation early returns happen before that reset; the first sandbox
# call in a gate is the socket scan, so this top-level init keeps sandbox()'s
# `[ -z "$sandbox_started" ]` test well-defined on those early returns (without
# it `set -u` aborted the gate with status 2 and hid the diagnostic behind the
# call's stderr redirection).
sandbox_started=""
# sandbox_never <tree> <command...>: the note of a start that never ran the
# command: the tree, what was to run (the command's first words, past `env`
# and its assignments: never a value of those), bwrap's first line.
sandbox_never() {
    sandbox_never_tree=$1
    shift
    if [ "${1-}" = env ]; then
        shift
        while [ $# -gt 0 ]; do
            case "$1" in *=*) shift ;; *) break ;; esac
        done
    fi
    sandbox_never_what=$(printf '%s %s' "${1-}" "${2-}" | sed 's/ *$//')
    sandbox_never_said=$(printf '%s\n' "$sandbox_said" | sed -n '/./{p;q;}')
    sandbox_never_line="sandbox: $sandbox_never_what in $sandbox_never_tree never started (bwrap exited $sandbox_rc: ${sandbox_never_said:-it said nothing})"
    echo "$sandbox_never_line" >&2
    printf '%s|%s|%s\n' "$sandbox_never_tree" "$sandbox_never_what" "$sandbox_never_line" \
        >>"${sandbox_note:-$work/sandbox-never-started}" 2>/dev/null || :
}
# sandbox_fault <note> [<scenario>]: the fact of a note (above); exits.
# <scenario> names the run in the fact (a job's scenario), else what the
# sandbox was to run.
sandbox_fault() {
    sandbox_checked=1
    sandbox_fault_entry=$(awk -F'|' -v c="$work/candidate" '$1 == c { print; exit }' "$1" 2>/dev/null)
    if [ -n "$sandbox_fault_entry" ] && [ -z "$base_only" ]; then
        # The candidate's tree. Its doing only when bwrap still will not
        # start there and does start in the base's: a start that failed once
        # and starts now was the host's, as is one that starts in neither.
        # sandbox_once, never sandbox: a probe notes nothing.
        sandbox_once "$work/candidate" true >/dev/null 2>&1 || :
        sandbox_fault_candidate=$sandbox_started
        sandbox_once "$work/baseline" true >/dev/null 2>&1 || :
        sandbox_fault_base=$sandbox_started
        # Once more in the candidate's, after the base's: a start that a
        # host race failed once (as the F-race does) does not make a
        # rejection.
        if [ -z "$sandbox_fault_candidate" ] && [ -n "$sandbox_fault_base" ]; then
            sandbox_once "$work/candidate" true >/dev/null 2>&1 || :
            sandbox_fault_candidate=$sandbox_started
        fi
        if [ -z "$sandbox_fault_candidate" ] && [ -n "$sandbox_fault_base" ]; then
            verdict rejected "the sandbox cannot start in the candidate's tree, where it starts in the base's: ${sandbox_fault_entry#*|*|}"
            exit 0
        fi
    else
        sandbox_fault_entry=$(sed -n '1p' "$1" 2>/dev/null)
    fi
    sandbox_fault_what=${sandbox_fault_entry#*|}
    sandbox_fault_what=${sandbox_fault_what%%|*}
    # Which tree it was, in the fact: the candidate's counts toward the
    # integrator's host-fault cap; the base's and the gate's own (the
    # socket scan) come before any candidate code ran, as a fault on the
    # base does, and do not (integrate.rs base_only_fault).
    case "${sandbox_fault_entry%%|*}" in
    "$work/candidate") sandbox_fault_tree=candidate ;;
    "$work/baseline") sandbox_fault_tree=base ;;
    *) sandbox_fault_tree=gate ;;
    esac
    host_fault "${2:-${sandbox_fault_what:-sandbox}}" sandbox "never started" \
        "${sandbox_fault_entry#*|*|}: a host fault, not a verdict on the candidate" \
        sandbox_never_started "$sandbox_fault_tree"
}

extract() {
    mkdir -p "$2"
    git --git-dir="$repo" archive "$1" | tar -x -C "$2"
}

# The socket scan: every socket the sandbox still shows that its uid may
# connect to (`find -writable`: connect() needs write permission, and a
# read-only mount does not take it away), other than the test database's,
# found inside the sandbox with the host's own find before any candidate
# code runs. Each is hidden from then on: its directory under an empty
# tmpfs when nothing the sandbox needs is in, above or below that directory
# (a socket in /data/tmp/chrome.X when TMPDIR did not name /data/tmp), else
# the socket file alone under /dev/null. The limit: a socket created after
# the scan, in a directory no tmpfs covers, is reachable.
mkdir "$work/socket-scan"
sandbox "$work/socket-scan" find / \( -path /proc -o -path /sys -o -path /dev \) -prune -o \
    -type s -writable -print >"$work/sockets" 2>/dev/null || true
# A scan that never ran found nothing to mask: the gate stops rather than
# run scenarios beside sockets it did not hide.
if [ -s "$work/sandbox-never-started" ]; then sandbox_fault "$work/sandbox-never-started" socket-scan; fi
# needed_by_sandbox <directory>: 0 when hiding the directory would hide
# something the sandbox uses (a system directory, PATH, a bound path), or
# the directory is one of those or above one.
sandbox_paths=$(printf '%s\n' /bin /etc /lib /lib32 /lib64 /libx32 /nix /gnu /opt /sbin /usr \
    "$work" "$scenarios" "$HOME" "$cargo_home" "$rustup_home" "$controller/scripts" "$gate_scripts" \
    "$controller/web/node_modules" "$scenario" "$db_socket" "$sandbox_db_mount" "$sandbox_db_dir" \
    "$PATH" | tr ':' '\n'
printf '%s%s' "$home_binds" "$hidden_path_dirs")
needed_by_sandbox() {
    [ "$1" = / ] && return 0
    printf '%s\n' "$sandbox_paths" | awk -v dir="${1%/}" '
        $0 == "" || $0 == "/" { next }
        { sub(/\/$/, "") }
        index(dir "/", $0 "/") == 1 || index($0 "/", dir "/") == 1 { found = 1; exit }
        END { exit !found }'
}
while IFS= read -r found_socket; do
    # The test database is bound at the fixed in-sandbox mount; the host
    # source path may also still be visible through the root bind when no
    # tmpfs covers it (the suite's socket case runs with TMPDIR unset).
    [ "$found_socket" = "$db_socket" ] && continue
    [ "$found_socket" = "$sandbox_db_mount" ] && continue
    found_dir=$(dirname "$found_socket")
    if needed_by_sandbox "$found_dir"; then
        mask="file $found_socket"
    else
        mask="directory $found_dir"
    fi
    case "
$socket_masks" in *"
$mask
"*) continue ;; esac
    socket_masks="$socket_masks$mask
"
done <"$work/sockets"
[ -z "$socket_masks" ] ||
    echo "| sockets hidden from the sandbox: $(printf '%s' "$socket_masks" | grep -c .)"

# 0 = built (or nothing to build), 127 = missing toolchain (command not found), 2 = did not build.
build() {
    [ -f "$scenarios/build" ] || return 0
    # The suite's seam (SPAWN_GATE_TEST_HOLD) holds this sandbox: the build
    # is where a vanished mask was a false "does not build". A hold file
    # that says `base-run` holds a base job's run instead (job_run).
    sandbox_hold_here=1
    [ "$(sandbox_hold_at)" != base-run ] || sandbox_hold_here=""
    build_status=0
    sandbox "$1" env ${gate_build_jobs:+"CARGO_BUILD_JOBS=$gate_build_jobs"} sh "$scenarios/build" >"$work/build.log" 2>&1 ||
        build_status=$?
    sandbox_hold_here=""
    [ "$build_status" -eq 0 ] || {
        bar '| build: ' "$work/build.log" | tail -n 30
        if [ "$build_status" -eq 127 ]; then
            return 127
        fi
        return 2
    }
}

# Host scenario slots. SPAWN_GATE_JOBS is one gate's own share, and every
# gate on a host once ran that many: an owner gate beside the integrator's
# (or the deploy's base-cache warm-up, which is a gate run too) doubled the
# host's scenario load, and on 2026-11-08 two gates' heavy scenarios at
# once starved a test past its wait and a task was rejected wrongly. So the
# host has one budget: every scenario run, from every gate, takes one of
# SPAWN_GATE_HOST_JOBS slots first, and a run waits when they are all
# taken.
#
# The claim sits in this file, in `job_run` (through `slot_acquire`), never
# in the integrator around it: whoever starts a gate — `spawn integrate`, an
# owner's hand-run, the deploy's warm-up — takes the same budget, with no
# configuration. A gate running two scenarios holds two slots (one per run's
# own subshell, one fd each, so the same process starting a second scenario
# claims a second slot and never re-counts the first). The number is the
# host's own statement, not each gate's: $HOME/.cache/spawn/gate-slots/host_jobs
# when it exists (the deploy writes it from the integrator's gate
# environment; the owner may edit it), else SPAWN_GATE_HOST_JOBS, else the
# value every gate is given (SPAWN_GATE_JOBS), else the hand-run default. The
# file wins so a hand-run shell cannot raise (or lower) the host's cap by
# carrying another value, and a gate started with a larger value cannot
# exceed it; the gate only reads the file, so no gate that runs first can
# decide it for the others. Without one, the gate says so in its output.
# The slots are files under $HOME/.cache/spawn/gate-slots (not under
# XDG_CACHE_HOME: the budget
# is the user's, and a hand-run gate with any XDG_CACHE_HOME still finds it;
# the gate makes it 0700), held by flock on an fd of the run's subshell: the
# kernel drops a lock when the fd closes, so a killed gate loses no slot and
# a run that never started takes none. A wait of more than one round is
# said while it is going (as a line beside the run's, so a waiting gate and
# a stalled one never look alike), and every ten minutes again while it
# lasts; the run's own block then records how long it waited and the slot
# it took. A wait is bounded: after SPAWN_GATE_SLOT_WAIT_SECS (default 1800,
# 30 min, well inside the integrator's gate wall clock) the run gives up,
# the gate says so, writes the no-room fact with `check` `host scenario
# slot` (its measure the wait, its threshold the budget) and exits 5 — the
# same class as a TMPDIR under its floor ("no room to judge now"): not a
# verdict, the task waits and is judged again after the room backoff, and
# the record says which check fell short. A hung holder therefore costs one
# judging's wait, not the host; the gate never holds a slot while giving up.
# The build hook is not a scenario and takes none (one per gate, and gates
# are few); everything that runs a scenario does — the base's runs and the
# cache warm-up's, the candidate's checks and the task scenario. Gates on
# different hosts have different budgets; the slots are per host, not per
# fleet.
#
# A warm claims last. A `--base-only` run (the deploy's warm-up, spawn
# integrate's warm after a landing) is `low`: it takes a slot only when no
# gate is waiting for one, through a demand lock beside the slots
# ($slot_dir/demand, fd 5; `slot_acquire` says how). So a warm runs in the
# slots the gates leave idle — during their builds, their test listings,
# between them — and a gate never waits behind a warm for more than the one
# run the warm already had when the gate arrived: there is no preemption,
# and a warm runs one job. When a warm and a gate share a base, they share
# its results too: each scenario's entry is judged under its key's lock
# (`base_job`), so whichever starts one first runs it and the other reads
# it.
#
# Parallel runs. The base's scenario runs, and then the candidate's, run
# SPAWN_GATE_JOBS at a time (above), the base's all done before any
# candidate code runs. Each run is a sandbox of its own: its own /tmp (so its
# own scratch, TMPDIR and tmux sockets), network namespace (its own ports:
# `spawn serve`, the fake engines) and PID namespace; a scenario names its
# databases bb_<n>_<name>_$$_<random>, and with a server of the gate's own
# (SPAWN_GATE_PG_IMAGE or SPAWN_GATE_PG_BIN) the server is the gate's alone.
# What runs of one tree share is the tree: cargo locks its target directory,
# and `spawn` is a copy no cargo command writes (see snapshot_bin). A scenario named in `<scenarios-dir>/serial` (one file name
# per line, `#` comments; read only by the gate, like `protected`) runs
# alone: nothing else of the gate runs beside it. That is for a scenario that
# takes a resource of the host every run shares; it is in that scenario's
# base cache key.
#
# The log and the verdict are the serial gate's, whatever finishes first:
# each run's block (its header, its output, its stage lines) is printed
# whole, in the scenario order, once it and every block before it are done,
# and the first failure in that order decides. Once one is known, the runs
# after it are stopped and the rest never start. An objective's second base
# run (an unsolved result needs two runs that agree) follows its first in the
# same slot: runs at other times, beside other neighbours, are better
# evidence of "unsolved" than two runs side by side, and a solved objective
# (most of them) costs one run, not two. A phase's time in the gate time line
# is its wall clock, and each phase says how many ran at once and the sum of
# its runs' own times.
#
# A job: one objective on the base (its runs) or one scenario on the
# candidate, in $jobs_dir/<phase>.<n>/: `scenario`, its runs' output
# (`log.<run>`, stdout and stderr; `out.<run>`, stdout alone: the metric is
# read from there, never from stderr; `status.<run>`), its block (`events`:
# `text <file>` and `stage <ms> <result>|<name>`, replayed by job_print so
# the stage lines go through stage_emit in order), and `result`, written
# last: the job is done. `job.pid` is its subshell; `pid`, while a run is
# going, the subshell bubblewrap is the child of (job_stop above).

# slot_acquire <job>: one of the host's scenario slots (see "Host scenario
# slots"), waiting while every one is taken; sets slot_held (the slot's
# path, empty when there is no budget), slot_n (its number) and
# slot_wait_ms. Taken in the run's own subshell, on fd 6, so the lock goes
# when the run's processes do. A wait past the first round leaves <job>/waiting
# for the gate's own loop to print, so a waiting gate is visible while it
# waits; the run's block then says how long it waited and the slot it took.
#
# Priority, on the demand lock ($slot_dir/demand, fd 5). A normal claimant
# holds it shared from just before its first scan until it holds a slot (or
# gives up): exactly while a gate wants a slot it does not have. A low one
# (a warm) scans only under the lock held exclusively, taken without
# waiting; when it cannot have it, a gate is waiting or scanning, so it
# takes no slot this round. No gate can start or be mid-scan while a warm
# scans, so a warm never takes the slot a waiting gate would have had. What
# is left is no preemption: a gate that arrives while a warm holds a slot
# waits out that one job of the warm (at most one: a warm runs one job, two
# runs at most, and keeps its slot between them: base_job).
slot_acquire() {
    slot_held="" slot_n="" slot_wait_ms=0 slot_said="" slot_gave_up=""
    [ "$gate_slots" -gt 0 ] || return 0
    rm -f "$1/waiting" "$1/waiting.said" "$1/waiting.said.n" 2>/dev/null || :
    slot_from=$(stage_now)
    if [ "$slot_priority" = normal ] && [ -e "$slot_dir/demand" ] &&
        { exec 5>>"$slot_dir/demand"; } 2>/dev/null; then
        flock -s 5 2>/dev/null || exec 5>&-
    fi
    while [ -z "$slot_held" ]; do
        slot_scan=1
        if [ "$slot_priority" = low ]; then
            slot_scan=""
            if [ ! -e "$slot_dir/demand" ]; then
                if [ ! -e "$slot_dir/slot.1" ]; then
                    # The slot files went away with it (a cache root cleaned
                    # under us): judge as before, as the scan does below.
                    gate_slots=0
                    return 0
                fi
                # The demand file alone went away: made again, so the warm
                # does not spin out its whole wait unable to scan. A normal
                # claimant that opened the old one before it went still holds
                # that one: until it has its slot, a warm may scan beside it.
                (umask 077 && : >>"$slot_dir/demand") 2>/dev/null || :
            fi
            if [ -e "$slot_dir/demand" ] && { exec 5>>"$slot_dir/demand"; } 2>/dev/null; then
                flock -n -x 5 2>/dev/null && slot_scan=1
            else
                # No demand lock to be had: no priority, as at the start
                # when it could not be made.
                slot_scan=1
            fi
        fi
        slot_i=1
        while [ -n "$slot_scan" ] && [ "$slot_i" -le "$gate_slots" ]; do
            if [ ! -e "$slot_dir/slot.$slot_i" ]; then
                # The slot files went away (a cache root cleaned under us):
                # judge as before rather than wait forever.
                exec 5>&-
                gate_slots=0
                return 0
            fi
            exec 6>>"$slot_dir/slot.$slot_i"
            if flock -n 6 2>/dev/null; then
                slot_held=$slot_dir/slot.$slot_i
                slot_n=$slot_i
                break
            fi
            exec 6>&-
            slot_i=$((slot_i + 1))
        done
        # A warm holds the demand lock only for its scan.
        [ "$slot_priority" != low ] || exec 5>&-
        if [ -z "$slot_held" ]; then
            slot_wait_ms=$(( $(stage_now) - slot_from ))
            if [ "$slot_wait_ms" -ge $((slot_wait * 1000)) ]; then
                # The bound: no room to judge now (see "Host scenario
                # slots"). Closing fd 5 drops the demand: giving up holds
                # nothing.
                exec 5>&-
                rm -f "$1/waiting" 2>/dev/null || :
                slot_gave_up=1
                return 0
            fi
            [ -n "$slot_said" ] || : >"$1/waiting" 2>/dev/null || :
            slot_said=1
            sleep 0.2
        fi
    done
    exec 5>&-
    [ -z "$slot_said" ] || rm -f "$1/waiting" 2>/dev/null || :
    slot_wait_ms=$(( $(stage_now) - slot_from ))
}
# spoken_wait <ms>: a wait in one line, as a person reads it ("2.1 s",
# "30.0 min").
spoken_wait() {
    if [ "$1" -ge 60000 ]; then
        printf '%s.%s min' "$(($1 / 60000))" "$((($1 % 60000) / 6000))"
    else
        printf '%s.%s s' "$(($1 / 1000))" "$((($1 % 1000) / 100))"
    fi
}
# slot_no_room <job>: the run gave up waiting for a slot: a fact about the
# host, written where only the integrator reads it and printed (the integrator
# reads the file, and its last line here when the write failed, so the slot
# keeps its shape either way), then exit 5 — no verdict, the task waits and
# is judged again. Nothing here holds a slot.
slot_no_room() {
    slot_gave=$(cat "$1/slot-waited" 2>/dev/null || echo 0)
    slot_name=$(cat "$1/scenario" 2>/dev/null || true)
    stage_close no_room
    gate_times
    stage_emit gate no_room "$(($(stage_now) - gate_started))" total
    echo "| $(basename "$slot_name"): gave up waiting for a host scenario slot after $(spoken_wait "$slot_gave") ($slot_busy)"
    gate_ensure_bin
    # The slot-shape no-room fact (check/waited/budget/scenario plus the
    # accumulated main-red list and commits); the emitter exits 5.
    "$SPAWN_GATE_BIN" emit-verdict no-room \
        --check "host scenario slot" \
        --waited-ms "$slot_gave" --budget "$gate_slots" \
        --scenario "$(basename "$slot_name")" \
        --main-red-file "$work/list-red-scenarios" \
        --base-check "${base_check_passed-}" \
        --base "$base_commit" --candidate "$candidate_commit"
    exit $?
}
slot_release() {
    [ -n "$slot_held" ] || return 0
    exec 6>&-
    slot_held=""
}

# slot_claim <job>: slot_acquire, and what the run's block says of it;
# fails when it gave up waiting, with the job done (abort, <job>/slot-waited:
# the printed handler states it, exit 5, rather than judging into a starved
# host).
slot_claim() {
    slot_acquire "$1"
    if [ -n "$slot_gave_up" ]; then
        job_say "| gave up waiting for a host scenario slot after $(spoken_wait "$slot_wait_ms") ($slot_busy)"
        printf 'waited %s for a host scenario slot (all %s taken, shared by every gate on this host)\n' \
            "$(spoken_wait "$slot_wait_ms")" "$gate_slots" >"$1/runs"
        printf '%s\n' "$slot_wait_ms" >"$1/slot-waited"
        job_done abort
        return 1
    fi
    if [ "$slot_wait_ms" -ge 200 ]; then
        job_say "| waited $((slot_wait_ms / 1000)).$((slot_wait_ms % 1000 / 100)) s for host scenario slot $slot_n of $gate_slots (shared by every gate on this host)"
    fi
}

# sandbox_hold_at: what the suite's hold file (SPAWN_GATE_TEST_HOLD) asks to
# hold: `base-run`, or the build (anything else).
sandbox_hold_at() {
    [ -n "${SPAWN_GATE_TEST_HOLD-}" ] && sed -n '1p' "$SPAWN_GATE_TEST_HOLD" 2>/dev/null || :
}

# job_run <job> <run> <tree> <scenario>: one run of the scenario in the
# built tree, in the sandbox, holding one of the host's scenario slots;
# returns its exit status. With slot_kept set, the caller already holds
# the slot (a low claimant's base job: below) and keeps it after the run.
job_run() {
    # This job's note of a sandbox that never started (sandbox_never): its
    # printer reads it, whatever the run's status says.
    sandbox_note=$1/never-started
    sandbox_hold_here=""
    if [ "$3" = "$work/baseline" ] && [ "$(sandbox_hold_at)" = base-run ]; then
        sandbox_hold_here=1
    fi
    if [ -z "$slot_kept" ]; then
        slot_claim "$1" || return 125
    fi
    {
        {
            run_status=0
            sandbox "$3" env SPAWN_BIN="$(spawn_bin "$3")" SPAWN_BASELINE_TREE="$work/baseline" \
                CARGO_TARGET_DIR="$3/target" sh "$4" 6>&- 8>&- &
            printf '%s\n' "$!" >"$1/pid"
            wait "$!" || run_status=$?
            rm -f "$1/pid"
            echo "$run_status" >"$1/status.$2"
        } | tee "$1/out.$2"
    } >"$1/log.$2" 2>&1
    [ -n "$slot_kept" ] || slot_release
    # The suite's seam (SPAWN_GATE_TEST_LOST_RUN): this run's status, gone.
    [ "${SPAWN_GATE_TEST_LOST_RUN-}" != "$(basename "$4")" ] || rm -f "$1/status.$2"
    # A run that left no status is one the gate lost, not one that exited
    # 1: that is the scenario's "an assertion failed", and two of them on
    # the base are a cached `unsolved` ("What is never cached"). 4 is no
    # scenario's code for anything, so the base's job aborts on it and
    # nothing is written; the block says what happened, since no scenario
    # exited 4.
    if ! grep -qxE '[0-9]+' "$1/status.$2" 2>/dev/null; then
        echo "gate: the run of $(basename "$4") left no status: the gate lost it (not an exit of the scenario's)" \
            >>"$1/log.$2" 2>/dev/null || :
        return 4
    fi
    return "$(cat "$1/status.$2")"
}
# The job's block, written by the job ($job, $job_part): text, and a stage
# line between two texts.
job_say() { printf '%s\n' "$*" >>"$job/text.$job_part"; }
job_output() { bar '| ' "$job/log.$1" | tail -n 60 >>"$job/text.$job_part"; }
job_stage() { # <ms> <result> <name>
    printf 'text %s\nstage %s %s|%s\n' "$job/text.$job_part" "$1" "$2" "$3" >>"$job/events"
    job_part=$((job_part + 1))
}
job_done() { # <result...>
    printf 'text %s\n' "$job/text.$job_part" >>"$job/events"
    printf '%s\n' "$*" >"$job/result.new" && mv -f "$job/result.new" "$job/result"
}
# job_print <job>: its block, as the serial gate printed it. The time of its
# runs is added up (phase_runs_ms, phase_runs) for the phase's line.
job_print() {
    while IFS= read -r event; do
        case "$event" in
        "text "*) [ ! -f "${event#text }" ] || cat -- "${event#text }" ;;
        "stage "*)
            event=${event#stage }
            run_stage "${event#* }" "${event%% *}"
            ;;
        esac
    done <"$1/events"
}
# run_stage <result>|<name> <ms>: the stage line of a run, counted.
run_stage() {
    phase_runs_ms=$((phase_runs_ms + $2))
    phase_runs=$((phase_runs + 1))
    stage_emit gate "${1%%|*}" "$2" "${1#*|}"
}

# snapshot_bin <tree>: the binaries the scenarios run (`spawn` as SPAWN_BIN and
# its sibling `spawn-hc` when built), copied to target/gate/, where no cargo
# command writes, as soon as the build hook has built the tree, and before
# anything else of the gate runs cargo in it. `cargo test` links
# target/debug/spawn again with the test build's features: the dev-dependencies
# turn on spawn-core's and spawn-host's `testing`. That covers check-tests while
# other scenarios run, and also the candidate's test listing, which runs before
# its scenarios. Until 2026-11-09 the candidate's copy was taken after that
# listing, so the candidate's scenarios ran a testing-featured binary and the
# base's ran the build hook's (rev-f, design-gate-time.md 3a). Both trees now
# run the build hook's binaries. Copied inside the sandbox: the tree is the
# candidate's. A tree with no such binary keeps the path its build would have
# made.
snapshot_bin() {
    sandbox "$1" sh -c '[ -f target/debug/spawn ] || exit 0
        mkdir -p target/gate && cp target/debug/spawn target/gate/spawn.new &&
        mv -f target/gate/spawn.new target/gate/spawn &&
        if [ -f target/debug/spawn-hc ] && [ ! -L target/debug/spawn-hc ]; then
            cp target/debug/spawn-hc target/gate/spawn-hc.new &&
            mv -f target/gate/spawn-hc.new target/gate/spawn-hc
        else
            rm -f target/gate/spawn-hc
        fi' >"$work/snapshot.log" 2>&1 || {
        bar '| snapshot: ' "$work/snapshot.log" | tail -n 5
        return 1
    }
}
spawn_bin() {
    if [ -f "$1/target/gate/spawn" ]; then
        printf '%s' "$1/target/gate/spawn"
    else
        printf '%s' "$1/target/debug/spawn"
    fi
}

# binary_hash <tree>: the sha256 of the binary pair the tree's scenarios run,
# the copies snapshot_bin made (target/gate/spawn and, when built, sibling
# target/gate/spawn-hc), or nothing: a tree whose build made no `spawn`, or a
# path that is a symlink / unreadable file. Read by the gate itself, outside
# the sandbox. It is what "the same binary" means for a result reused from the
# base: the build hook builds `spawn` and `spawn-hc`, SPAWN_BIN runs
# target/gate/spawn alongside target/gate/spawn-hc, and changing either binary
# invalidates `# reads: binary`.
binary_hash() {
    [ -f "$1/target/gate/spawn" ] && [ ! -L "$1/target/gate/spawn" ] || return 0
    bh_spawn=$(sha256sum <"$1/target/gate/spawn" 2>/dev/null | cut -d' ' -f1) || return 0
    [ -n "$bh_spawn" ] || return 0
    if [ -L "$1/target/gate/spawn-hc" ]; then
        return 0
    elif [ -f "$1/target/gate/spawn-hc" ]; then
        bh_hc=$(sha256sum <"$1/target/gate/spawn-hc" 2>/dev/null | cut -d' ' -f1) || return 0
        [ -n "$bh_hc" ] || return 0
        printf 'spawn %s\nspawn-hc %s\n' "$bh_spawn" "$bh_hc" | sha256sum | cut -d' ' -f1
    else
        printf '%s\n' "$bh_spawn"
    fi
}

serial_list=""
if [ -f "$scenarios/serial" ]; then
    serial_list=$(grep -v '^#' "$scenarios/serial" | grep . || true)
fi
# runs_alone <scenario>: 0 when the serial list names it.
runs_alone() {
    [ -n "$serial_list" ] && printf '%s\n' "$serial_list" | grep -qxF -- "$(basename "$1")"
}
# solo_run <job> <name>: a regression that failed twice (two exit 1s) on the
# candidate beside the gate's other jobs, and passed on the base alone on a
# fresh server (a check: on the base beside the other jobs, $solo_base_how,
# objective 208 (c)), runs once more on the candidate under the base's
# conditions: alone (the job holds alone.now since the base's runs), on a
# fresh test server of its own from the gate's template, in a fresh
# sandbox ("Like for like before a rejection" in the header). It sets
# run_status: the candidate failure's 1, `load_sensitive`, `harness` (with
# <job>/solo) or `abort`. Returns 1 when the job was taken from its slot
# (slot-waited), for the caller to stop as after any run.
solo_run() {
    solo_name="$run_name (alone)"
    solo_as=", as the base ran"
    [ -z "${solo_base_how-}" ] || solo_as=""
    job_say "| == $solo_name: it failed at $gate_jobs at a time on the candidate and the base passes it ${solo_base_how-alone}: once more on the candidate, alone, on a fresh test server$solo_as"
    solo_pg=""
    if [ -n "$gate_pg" ]; then
        gate_pg_pid=""
        if ! gate_pg_start "$1/pg.solo" 1; then
            gate_pg_stop
            printf '%s\n' "$on_candidate on the candidate; $base_runs on the base, run now; no run alone" >"$1/runs"
            echo "the test server of its own for the candidate's run alone did not start" >"$1/infrastructure"
            run_status=abort
            return 0
        fi
        solo_pg=1
        sandbox_db_socket=$gate_pg_socket
        job_say "| test database: a server of its own for the candidate's run alone, up in $gate_pg_ms ms"
    fi
    run_at=$(stage_now)
    solo=0
    job_run "$1" 6 "$work/candidate" "$job_scenario" || solo=$?
    solo_ms=$(($(stage_now) - run_at))
    if [ -n "$solo_pg" ]; then
        gate_pg_stop
        sandbox_db_socket=""
    fi
    [ ! -e "$1/slot-waited" ] || return 1
    job_output 6
    job_stage "$solo_ms" "exit $solo" "$solo_name"
    loaded=$on_candidate
    on_candidate="$loaded at $gate_jobs at a time, then $solo alone"
    printf '%s\n' "$on_candidate on the candidate; $base_runs on the base, run now" >"$1/runs"
    # Slower alone than the base by both twice and this much is a change of
    # the candidate's, not load (the suite's seam: SPAWN_GATE_SOLO_SLOW_MS).
    solo_slack=${SPAWN_GATE_SOLO_SLOW_MS-15000}
    case "$solo_slack" in '' | *[!0-9]*) solo_slack=15000 ;; esac
    case "$solo" in
    0)
        if [ "$solo_ms" -gt $((2 * base_ms_max)) ] && [ "$solo_ms" -gt $((base_ms_max + solo_slack)) ]; then
            echo "slower alone than the base (alone $solo_ms ms, the base $base_ms_list ms)" >"$1/slower"
            job_say "| $2 passes alone on the candidate but slower than the base by more than twice and $solo_slack ms (alone $solo_ms ms, the base $base_ms_list ms; $on_candidate): candidate failure"
            run_status=1
        else
            job_say "| $2: load-sensitive: fails at $gate_jobs at a time ($loaded), passes alone ($solo) as the base does ($base_runs): not this candidate's failure; root fix wanted"
            echo "load-sensitive on the candidate: fails at $gate_jobs at a time ($loaded), passes alone ($solo) as the base does ($base_runs): no verdict" >"$1/reason"
            # The JSONL record is built by the same byte-parity emitter the
            # cannot_judge fact embeds; stdout is the one JSON object line.
            "$SPAWN_GATE_BIN" load-sensitive-record \
                --scenario "$2" \
                --runs "$loaded at $gate_jobs at a time; $solo alone" \
                --base "$base_runs ${solo_base_how-alone}" \
                --solo-ms "$solo_ms" \
                --base-ms "$base_ms_list" >"$1/load-sensitive"
            run_status=load_sensitive
        fi
        ;;
    1)
        job_say "| $2 fails on the candidate ($on_candidate) and passes on the base, run now ($base_runs): candidate failure, alone too"
        run_status=1
        ;;
    *)
        # The harness's own exit alone: no verdict, as the vote rule's.
        : >"$1/solo"
        run_status=harness
        ;;
    esac
    return 0
}
# The owner's list of validators known to be broken (see the header: "A
# validator the owner knows is broken"), read as `serial` is.
quarantine_list=""
if [ -f "$scenarios/quarantined" ]; then
    quarantine_list=$(grep -v '^#' "$scenarios/quarantined" | grep . || true)
fi
# is_quarantined <scenario>: 0 when the list names it and it is not the
# task's own scenario, which no list skips.
is_quarantined() {
    [ -n "$quarantine_list" ] && [ "$1" != "$scenario" ] &&
        printf '%s\n' "$quarantine_list" | grep -qxF -- "$(basename "$1")"
}

# The order runs start in (design-gate-time.md, cut B). The log and the
# verdict keep the scenario order (above); only the start order changes,
# and only with more than one run at a time: the runs on the serial list
# first, one by one, while nothing else runs (together, not scattered
# between the others, where each would wait for the runs before it to end
# and leave slots idle); then the job's own task and check-tests (`head`:
# the candidate's runs that decide most often); then the rest, longest
# first by the time the scenario's last completed run took in that phase,
# a scenario with no time yet first among them. The longest runs no longer
# start last and leave one slot busy alone at the end: on Spawn's measured
# phases about 80 s each (sim2.py). The times are the host's, under
# ${XDG_CACHE_HOME:-~/.cache}/spawn/gate-times/<the repository's root
# commit>/<phase>.<scenario>: one number, milliseconds, written after a run
# that completed (exit 0, solved or unsolved), read by the next gate of the
# same repository; never in a base cache key: the order changes no result.
# What it costs: a failure late in the scenario order may be found later,
# and a run's neighbours change (what `serial` is for).
gate_times_dir=""
# job_times_dir: the repository's directory of times, made once.
job_times_dir() {
    if [ -z "$gate_times_dir" ]; then
        jt_root=$(git --git-dir="$repo" rev-list --max-parents=0 "$base_commit" 2>/dev/null | LC_ALL=C sort | head -n 1)
        gate_times_dir=${XDG_CACHE_HOME:-$HOME/.cache}/spawn/gate-times/${jt_root:-unknown}
        mkdir -p "$gate_times_dir" 2>/dev/null || :
    fi
    printf '%s' "$gate_times_dir"
}
# job_time <phase> <scenario name>: its last completed run's milliseconds,
# or nothing.
job_time() {
    jt_held=$(cat "$(job_times_dir)/$1.$2" 2>/dev/null) || jt_held=""
    case "$jt_held" in '' | *[!0-9]*) ;; *) printf '%s' "$jt_held" ;; esac
}
# job_time_note <phase> <job>: the time of a job that completed, for the
# next gate's order. Its runs' stage times added (an objective's two base
# runs are one job, run in one slot), and a candidate run's last (`ms`, its
# stage line said when it is printed).
job_time_note() {
    case "$(cat "$2/result" 2>/dev/null)" in 0 | solved | unsolved) ;; *) return 0 ;; esac
    [ ! -e "$2/slot-waited" ] && [ ! -s "$2/never-started" ] || return 0
    jn_ms=$(awk '$1 == "stage" { ms += $2 } END { print ms + 0 }' "$2/events" 2>/dev/null) || return 0
    jn_last=$(cat "$2/ms" 2>/dev/null) || jn_last=0
    case "$jn_last" in '' | *[!0-9]*) jn_last=0 ;; esac
    jn_ms=$((jn_ms + jn_last))
    [ "${jn_ms:-0}" -gt 0 ] 2>/dev/null || return 0
    jn_file=$(job_times_dir)/$1.$(basename "$(cat "$2/scenario")")
    printf '%s\n' "$jn_ms" >"$jn_file.$$" 2>/dev/null && mv -f "$jn_file.$$" "$jn_file" 2>/dev/null ||
        rm -f "$jn_file.$$" 2>/dev/null || :
}
# job_order <phase> <count>: the start order of $jobs_dir/<phase>.1 ..
# <count> (above), their numbers in jo_order; said in the log when it is
# not the scenario order.
job_order() {
    jo_i=1 jo_known=0 jo_rest=0
    : >"$work/order.$1"
    while [ "$jo_i" -le "$2" ]; do
        jo_job=$jobs_dir/$1.$jo_i
        if [ -e "$jo_job/first" ]; then
            # A known failure first: before the serial list too, and
            # alone like them (its job has both marks).
            jo_group=-1 jo_ms=0
        elif [ -e "$jo_job/alone" ]; then
            jo_group=0 jo_ms=0
        elif [ -e "$jo_job/head" ]; then
            jo_group=1 jo_ms=0
        else
            jo_group=2
            jo_ms=$(job_time "$1" "$(basename "$(cat "$jo_job/scenario")")")
            # A result already (a cache hit) never starts: not counted.
            if [ ! -e "$jo_job/result" ]; then
                jo_rest=$((jo_rest + 1))
                [ -z "$jo_ms" ] || jo_known=$((jo_known + 1))
            fi
            [ -n "$jo_ms" ] || jo_ms=999999999999
        fi
        [ "$gate_jobs" -gt 1 ] || [ "$jo_group" -lt 0 ] || jo_group=0 jo_ms=0
        printf '%s %s %s\n' "$jo_group" "$jo_ms" "$jo_i" >>"$work/order.$1"
        jo_i=$((jo_i + 1))
    done
    jo_order=$(sort -k1,1n -k2,2nr -k3,3n "$work/order.$1" | awk '{ printf "%s%s", sep, $3; sep = " " }')
    if [ "$jo_order" != "$(seq -s ' ' 1 "$2")" ] && [ "$2" -gt 0 ]; then
        jo_names=""
        for jo_i in $jo_order; do
            [ ! -e "$jobs_dir/$1.$jo_i/result" ] || continue
            jo_names="$jo_names $(basename "$(cat "$jobs_dir/$1.$jo_i/scenario")")"
        done
        [ -z "$jo_names" ] ||
            echo "| $1 start order (serial list first, then the task and check-tests, then longest first by the last runs' times, $jo_known of $jo_rest known):$jo_names"
    fi
}

# run_jobs <phase> <count> <start> <finished> <printed>: the jobs
# $jobs_dir/<phase>.1 .. <count>, $gate_jobs at a time, in order. A job with
# a result already (a cache hit) is not started. <start> <job> runs one, in
# a background subshell; <finished> <job> <n> hears of each started job as
# it ends and may lower jobs_stop (no job after it is needed); <printed>
# <job> <n> prints each in order, and may end the gate.
run_jobs() {
    rj_phase=$1 rj_count=$2 rj_start=$3 rj_finished=$4 rj_printed=$5
    jobs_stop=$rj_count
    rj_print=1 rj_running="" rj_busy=0 rj_alone=""
    job_order "$rj_phase" "$rj_count"
    rj_pending=$jo_order
    while [ "$rj_print" -le "$jobs_stop" ]; do
        rj_changed=""
        rj_left="" rj_blocked=""
        for rj_next in $rj_pending; do
            # Past the first decisive run in the scenario order: never needed.
            [ "$rj_next" -le "$jobs_stop" ] || continue
            rj_job=$jobs_dir/$rj_phase.$rj_next
            [ ! -e "$rj_job/result" ] || continue
            # In order: one that cannot start yet holds back every one after it.
            if [ -n "$rj_blocked" ] || [ -n "$rj_alone" ]; then
                rj_left="$rj_left $rj_next"
                continue
            fi
            if [ -e "$rj_job/alone" ]; then
                if [ "$rj_busy" -ne 0 ]; then
                    rj_blocked=1 rj_left="$rj_left $rj_next"
                    continue
                fi
                rj_alone=$rj_next
            elif [ "$rj_busy" -ge "$gate_jobs" ]; then
                rj_blocked=1 rj_left="$rj_left $rj_next"
                continue
            fi
            # The gate's traps are not the job's; a failure inside it is
            # its result (`error`), never a silent end.
            (
                trap - EXIT HUP INT TERM
                "$rj_start" "$rj_job" || :
                [ -e "$rj_job/result" ] || {
                    job=$rj_job
                    job_part=error
                    job_say "| gate: the run of $(basename "$(cat "$rj_job/scenario")") ended without a result"
                    job_done error
                }
            ) </dev/null >>"$rj_job/errors" 2>&1 &
            printf '%s\n' "$!" >"$rj_job/job.pid"
            phase_started=$((phase_started + 1))
            rj_running="$rj_running $rj_next"
            rj_busy=$((rj_busy + 1))
            rj_changed=1
        done
        rj_pending=$rj_left
        rj_still=""
        for rj_i in $rj_running; do
            rj_job=$jobs_dir/$rj_phase.$rj_i
            # A run waiting for a host scenario slot says so while it waits,
            # and every ten minutes again: a stalled gate and a waiting one
            # must never look alike, and a holder that never ends (a hung
            # gate without a timeout) must stay visible.
            if [ -e "$rj_job/waiting" ]; then
                rj_wait_name=$(basename "$rj_job")
                if [ ! -e "$rj_job/waiting.said" ]; then
                    echo "| $rj_wait_name: waiting for a host scenario slot ($slot_busy)"
                    : >"$rj_job/waiting.said" 2>/dev/null || :
                    echo 0 >"$rj_job/waiting.said.n" 2>/dev/null || :
                else
                    rj_wait_from=$(date -r "$rj_job/waiting" +%s 2>/dev/null || echo 0)
                    rj_wait_due=$((($(date +%s) - rj_wait_from) / 600))
                    rj_wait_said=$(cat "$rj_job/waiting.said.n" 2>/dev/null || echo 0)
                    if [ "$rj_wait_due" -gt "$rj_wait_said" ] && [ "$rj_wait_due" -gt 0 ]; then
                        echo "| $rj_wait_name: still waiting for a host scenario slot ($((rj_wait_due * 10)) min; $slot_busy)"
                        echo "$rj_wait_due" >"$rj_job/waiting.said.n" 2>/dev/null || :
                    fi
                fi
            fi
            # A subshell gone without a result (killed by someone else) is
            # an error, not a wait forever.
            if [ ! -e "$rj_job/result" ] && ! kill -0 "$(cat "$rj_job/job.pid")" 2>/dev/null &&
                [ ! -e "$rj_job/result" ]; then
                { echo "gate: the run of $(basename "$(cat "$rj_job/scenario")") was killed"; cat "$rj_job/errors"; } |
                    bar '| ' >"$rj_job/text.killed"
                printf 'text %s\n' "$rj_job/text.killed" >>"$rj_job/events"
                echo error >"$rj_job/result"
            fi
            if [ -e "$rj_job/result" ]; then
                "$rj_finished" "$rj_job" "$rj_i"
                job_time_note "$rj_phase" "$rj_job"
                [ "$rj_alone" != "$rj_i" ] || rj_alone=""
                rj_busy=$((rj_busy - 1))
                rj_changed=1
            else
                rj_still="$rj_still $rj_i"
            fi
        done
        rj_running=""
        for rj_i in $rj_still; do
            if [ "$rj_i" -gt "$jobs_stop" ]; then
                job_stop "$jobs_dir/$rj_phase.$rj_i"
                [ "$rj_alone" != "$rj_i" ] || rj_alone=""
                rj_busy=$((rj_busy - 1))
                rj_changed=1
            else
                rj_running="$rj_running $rj_i"
            fi
        done
        # A run that asks to be alone part-way (<job>/alone.asked: a
        # regression's base run after the candidate's, candidate_job): no
        # job starts while it waits or runs, as for one on the serial
        # list, and it is let go (<job>/alone.now) once nothing else of
        # the gate runs: every other job has ended, or waits to be alone
        # itself. It stays alone until its job ends.
        if [ -z "$rj_alone" ]; then
            for rj_i in $rj_running; do
                rj_job=$jobs_dir/$rj_phase.$rj_i
                if [ -e "$rj_job/alone.asked" ] && [ ! -e "$rj_job/alone.now" ]; then
                    rj_alone=$rj_i
                    break
                fi
            done
        fi
        if [ -n "$rj_alone" ] && [ -e "$jobs_dir/$rj_phase.$rj_alone/alone.asked" ] &&
            [ ! -e "$jobs_dir/$rj_phase.$rj_alone/alone.now" ]; then
            rj_beside=""
            for rj_i in $rj_running; do
                [ "$rj_i" != "$rj_alone" ] || continue
                rj_job=$jobs_dir/$rj_phase.$rj_i
                [ -e "$rj_job/alone.asked" ] && [ ! -e "$rj_job/alone.now" ] || rj_beside=1
            done
            if [ -z "$rj_beside" ]; then
                : >"$jobs_dir/$rj_phase.$rj_alone/alone.now"
                rj_changed=1
            fi
        fi
        while [ "$rj_print" -le "$jobs_stop" ] && [ -e "$jobs_dir/$rj_phase.$rj_print/result" ]; do
            "$rj_printed" "$jobs_dir/$rj_phase.$rj_print" "$rj_print"
            rj_print=$((rj_print + 1))
            rj_changed=1
        done
        [ -n "$rj_changed" ] || sleep 0.2
    done
    for rj_i in $rj_running; do
        job_stop "$jobs_dir/$rj_phase.$rj_i"
    done
}

# phase_start: the clock of a phase's runs starts.
phase_start() { # <base|candidate>
    # A phase that starts before any stage (a base read whole from the
    # cache) ends the setup too.
    [ -n "${setup_ms-}" ] || setup_ms=$(($(stage_now) - gate_started))
    phase_open=$1
    phase_at=$(stage_now)
    phase_base_ms=$base_ms
    phase_candidate_ms=$candidate_ms
    phase_runs_ms=0
    phase_runs=0
    phase_started=0
}
# phase_time <base|candidate>: the phase's time is its wall clock, not the
# sum of its runs' (the stage lines added those up); said once.
phase_time() {
    [ "$phase_started" -gt 0 ] || return 0
    phase_started=0
    phase_wall=$(($(stage_now) - phase_at))
    case "$1" in
    base) base_ms=$((phase_base_ms + phase_wall)) ;;
    candidate) candidate_ms=$((phase_candidate_ms + phase_wall)) ;;
    esac
    [ "$phase_runs" -gt 0 ] || return 0
    echo "| $1 runs: $phase_runs in $((phase_wall / 1000)) s, $gate_jobs at a time" \
        "(their own time: $((phase_runs_ms / 1000)) s)"
}

run_static_check() {
    rust_gate=$(gate_rust_bin) || {
        echo "gate: spawn-gate binary is required for static checks (set SPAWN_GATE_BIN or build from $gate_root)" >&2
        exit 3
    }
    rc=0
    "$rust_gate" static-check "$@" --reason-file "$work/static.reason" || rc=$?
    case "$rc" in
    0) return 0 ;;
    1)
        verdict rejected "$(cat "$work/static.reason")"
        exit 0
        ;;
    *)
        echo "gate: spawn-gate static-check failed (exit $rc)" >&2
        exit 3
        ;;
    esac
}

# The changed paths, as they are: no rename detection (a move lists the old
# path too, so a protected file cannot be moved away), no quoting
# (core.quotePath would print "scripts/\303\251.sh", quotes included, and a
# quoted path matches no prefix), NUL-separated. Static checks run through
# `spawn-gate static-check` (the pinned standalone release).
git -c core.quotePath=false --git-dir="$repo" diff --no-renames --no-ext-diff --name-only -z \
    "$base_commit" "$candidate_commit" >"$work/changed.nul"
# The strict binary trust chain lives in scripts/rsi/gate-bin.sh, shared with
# scripts/rsi/test-gate.sh and test-gate-bin.sh. It is sourced only now, after
# the early masked-root/TMPDIR and CLI checks above, so a fixture that copies
# only gate.sh still reaches those diagnostics (Codex R3 P1 #1).
# shellcheck source=scripts/rsi/gate-bin.sh
. "$(dirname "$0")/gate-bin.sh"
# Resolve the static-check binary once in this process and export it: the
# run_static_check captures below and the cache-key block later then take the
# strict explicit-source branch of gate_rust_bin() and hash the very same
# file (finding 12 includes its SHA-256 in gate_key). A resolution failure is
# a harness/setup error (exit 3), never a verdict.
gate_resolved_bin=$(gate_rust_bin) || {
    echo "gate: spawn-gate binary is required for static checks (set SPAWN_GATE_BIN or build from $gate_root)" >&2
    exit 3
}
# Snapshot the resolved binary into this invocation's private 0700 scratch
# directory as a read-only (0500) copy and point SPAWN_GATE_BIN at the pin.
# Every static stage re-resolves through the strict SPAWN_GATE_BIN branch and
# the cache-key SHA-256 hashes this same immutable file, so a concurrent
# rebuild or a later mutation of the source output cannot change the bytes the
# stages execute or the key hashes mid-invocation (Codex R3 P1 #4).
gate_pinned_bin=$(gate_pin_binary "$gate_resolved_bin" "$work/gate-bin-pin") || {
    echo "gate: cannot pin the resolved spawn-gate binary: $gate_resolved_bin" >&2
    exit 3
}
export SPAWN_GATE_BIN="$gate_pinned_bin"
run_static_check --stage paths --changed-nul "$work/changed.nul" --protected "$scenarios/protected"
tr '\000' '\n' <"$work/changed.nul" >"$work/changed"
changed=$(cat "$work/changed")

extract "$baseline" "$work/baseline"
extract "$candidate" "$work/candidate"

# `[package] build = "tools/gen.rs"` names a build script by another name.
run_static_check --stage build-keys --candidate-dir "$work/candidate"
# What the text check cannot see (an escaped key, a `build.rs` the base
# already had), cargo's own reading of the manifests does: no workspace
# member may have a build script. `cargo metadata --no-deps` reads manifests
# and runs nothing; it runs sandboxed all the same.
if [ -f "$work/candidate/Cargo.toml" ] && command -v cargo >/dev/null 2>&1; then
    if ! sandbox "$work/candidate" cargo metadata --no-deps --offline --format-version 1 \
        >"$work/metadata.json" 2>"$work/metadata.log"; then
        bar '| metadata: ' "$work/metadata.log" | tail -n 20
        verdict rejected "candidate's manifests do not parse"
        exit 0
    fi
    if grep -q '"custom-build"' "$work/metadata.json"; then
        echo "| a workspace member of the candidate has a build script"
        verdict rejected "candidate adds build-time code (a build script target)"
        exit 0
    fi
    # A proc-macro crate of the workspace runs at compile time too, and the
    # deploy compiles outside any sandbox.
    if grep -q '"proc-macro"' "$work/metadata.json"; then
        echo "| a workspace member of the candidate is a proc-macro crate"
        verdict rejected "candidate adds build-time code (a proc-macro crate)"
        exit 0
    fi
    # A local crate outside the workspace (a path dependency the workspace
    # excludes, or does not include) is compiled too, and `--no-deps` does
    # not list it. The whole dependency graph, offline, in the sandbox: a
    # package with no source (a local path) and a proc-macro or build-script
    # target is refused when the base has none at that path, or when the
    # diff touches its directory. Registry crates are the lockfile's, which
    # a reviewer reads; they are not this check's.
    if ! command -v jq >/dev/null 2>&1; then
        echo "gate: jq is required to read cargo metadata" >&2
        exit 3
    fi
    # local_build_time <writable dir> <tree>: `<directory>\t<name>` of each
    # local package with a build-time target, the directory relative to the
    # tree.
    # The host's platform only: the graph of every platform names crates
    # (wasm's js-sys) this host never fetched, and offline cannot resolve
    # them; this host's build compiles only its own platform's.
    host_triple=$(cd "$work" && rustc -vV 2>/dev/null | sed -n 's/^host: //p')
    local_build_time() {
        sandbox "$1" cargo metadata --offline --format-version 1 --manifest-path "$2/Cargo.toml" \
            ${host_triple:+--filter-platform "$host_triple"} \
            >"$work/metadata-full.json" 2>>"$work/metadata.log" || return 1
        jq -r --arg tree "$2/" '
            .packages[] | select(.source == null)
            | select([.targets[].kind[]] | any(. == "proc-macro" or . == "custom-build"))
            | "\(.manifest_path | ltrimstr($tree) | sub("/?Cargo.toml$"; ""))\t\(.name)"' \
            "$work/metadata-full.json" | LC_ALL=C sort
    }
    : >"$work/build-time.base"
    if ! local_build_time "$work/candidate" "$work/candidate" >"$work/build-time.candidate"; then
        bar '| metadata: ' "$work/metadata.log" | tail -n 20
        # Only a candidate whose base resolves here is rejected for it. A
        # base that does not resolve either says this host's registry lacks
        # a crate main needs (a runner never sent it, a pruned cache): a
        # fact about the host, never a verdict on the work (exit 6,
        # `cannot_judge`; the integrator judges again after its backoff).
        if [ -f "$work/baseline/Cargo.toml" ] && {
            mkdir -p "$work/base-metadata"
            ! local_build_time "$work/base-metadata" "$work/baseline" >/dev/null
        }; then
            echo "| dependencies: cannot judge: the base's dependency graph does not resolve offline" \
                "on this host either (its cargo registry lacks a crate the base needs)"
            [ -z "$base_only" ] || exit 4
            cannot_judge dependencies 1
        fi
        verdict rejected "candidate's dependency graph does not resolve offline"
        exit 0
    fi
    # The base's: from its read-only tree, cargo writing nowhere but a
    # directory of its own. A base cargo cannot read counts as having none.
    if [ -s "$work/build-time.candidate" ] && [ -f "$work/baseline/Cargo.toml" ]; then
        mkdir -p "$work/base-metadata"
        local_build_time "$work/base-metadata" "$work/baseline" >"$work/build-time.base" ||
            : >"$work/build-time.base"
    fi
    new_build_time=$(LC_ALL=C comm -23 "$work/build-time.candidate" "$work/build-time.base" | cut -f2)
    # One the base had, at the same path, is new to the candidate when the
    # diff touches its directory.
    edited_build_time=$(LC_ALL=C comm -12 "$work/build-time.candidate" "$work/build-time.base" |
        while IFS='	' read -r crate_dir crate_name; do
            printf '%s\n' "$changed" | awk -v dir="$crate_dir/" 'dir == "/" || index($0, dir) == 1 { found = 1 } END { exit !found }' &&
                printf '%s\n' "$crate_name"
        done || true)
    new_build_time=$(printf '%s\n%s\n' "$new_build_time" "$edited_build_time" | grep . || true)
    if [ -n "$new_build_time" ]; then
        echo "| local crates with build-time code, new or changed: $(echo "$new_build_time" | tr '\n' ' ')"
        verdict rejected "candidate adds build-time code (a local proc-macro or build script outside the workspace: $(echo "$new_build_time" | tr '\n' ' ' | sed 's/ $//'))"
        exit 0
    fi
fi

# The candidate's lint config, crate-level lint attributes, and touched Rust
# tests (empty-body + spawn-check AST audit) run through `spawn-gate`. The
# touched-range parsing is done in Rust from the raw `-U0` diff: Git
# C-quotes headers for paths containing tabs, backslashes or double quotes
# even with core.quotePath=false, and an AWK line parser would truncate or
# skip those paths. The Rust diff parser decodes the C-escapes, confines
# paths to the tree, and fails closed on malformed hunks.
git -c core.quotePath=false --git-dir="$repo" diff -U0 --no-renames --no-color --no-ext-diff --no-textconv --src-prefix=a/ --dst-prefix=b/ \
    "$base_commit" "$candidate_commit" -- '*.rs' >"$work/touched-rust.diff"
run_static_check --stage lints-and-tests --base-dir "$work/baseline" --candidate-dir "$work/candidate" --touched-diff "$work/touched-rust.diff"

# The base's result for each objective scenario and for the task scenario,
# decided before any candidate code runs: the base shares the test server
# with the candidate, which could otherwise sabotage the base's run and turn
# a solved objective into "unsolved". Exit 0 = solved, 1 = unsolved; any
# other exit is a harness error and aborts the gate (no verdict). An
# unsolved result needs two runs that agree.
#
# The base cache. A result is cached in $base_cache (which the sandbox
# cannot see, let alone write), keyed by everything that decides it:
# - the base commit;
# - the scenario's blob (`git hash-object`);
# - the gate: this file's blob and that of the URL parser it sources (it
#   shapes the sandbox's database URL);
# - the scenarios directory's other files, but its scenarios and the lists
#   only the gate reads (`protected`, `retired-tests`, `serial`, `quarantined`): the build hook, the
#   `bind` list's text, helpers a scenario runs from beside it;
# - each directory the `bind` list names, by a fingerprint of what is
#   installed there: the blobs of its `.modules.yaml` and `.pnpm/lock.yaml`
#   (pnpm's record of an install) when either is present, and otherwise a
#   listing of everything under it, symlinks not followed (path, type, size,
#   modification time, link target). A `pnpm install` rewrites those, so the
#   next gate judges the base again; a file edited inside a directory that
#   has the markers, without an install, is not seen;
# - the files the scenario names on its code lines, and those they name in
#   turn: a path `scripts/...` is the controller's (the scenarios source
#   `$controller/scripts/blackbox/assertions.sh` and
#   `$controller/scripts/pg-url.sh`), a directory is all of its files, a
#   `<name>.sh` is a sibling scenario; one that does not exist is keyed as
#   missing. A controller file no scenario names (the black-box runner,
#   the e2e) changes no objective's key. A code line that reaches into
#   scripts/ indirectly (`scripts/$name`, `cd "$controller/scripts"` and a
#   relative path after it) keys all of the controller's scripts/;
# - the tools the scenarios run, asked in the sandbox inside the base tree
#   (whose rust-toolchain.toml picks the Rust toolchain): `rustc -vV`,
#   `cargo -V`, `node --version`, `psql -V`, `git --version`,
#   `python3 -V`, `jq --version`, and the test server's
#   `server_version_num`, asked over its socket.
# An entry is written only here, after a completed base run, and only
# "solved" or "unsolved" (or `cannot_judge`, exit 6), each by the scenario's
# own exit code and never for a harness error or a run the gate lost ("What
# is never cached"); an entry that cannot be read, or holds anything
# else, is a miss, judged again and rewritten. Candidate runs are never
# cached. A hit touches its entry: spawn-maintenance removes entries no
# gate used for 14 days (scripts/maintenance.sh). The log says which
# results came from the cache. A `solved` entry also names the binary the
# run that wrote it ran, on its last line (`binary <sha256>`: binary_hash,
# taken after the build and found the same after the run), when the tree
# built one: not in the key, which is known before any build, but beside
# the result, for "Results reused from the base".
#
# - whether the scenario runs alone (the `serial` list): a scenario put on
#   it because it collides with its neighbours is judged again, alone;
# - with a server of the gate's own, the id of its programs (the image's,
#   or a hash of SPAWN_GATE_PG_BIN's), with the server's version: a result taken on a clean server is not one
#   taken on the shared server.
# A lock per key (flock on `<key>.lock` beside the entry, hidden with it)
# makes a gate that misses wait while another gate of this host (the
# deploy's base-only run) judges the same key, and then read its entry,
# instead of judging it twice.
#
# Not keyed: the state candidate code leaves on the shared test server
# (roles, databases, settings), when the gate has no server of its own
# (SPAWN_GATE_PG_IMAGE or SPAWN_GATE_PG_BIN); integrate.rs runs one such
# gate at a time.
blob() { git hash-object --no-filters -- "$1"; }
gate_key="gate $(blob "$0")"
[ -f "$(dirname "$0")/../pg-url.sh" ] && gate_key="$gate_key $(blob "$(dirname "$0")/../pg-url.sh")"
[ -f "$(dirname "$0")/gate-pg.sh" ] && gate_key="$gate_key $(blob "$(dirname "$0")/gate-pg.sh")"
# The trust-chain library is gate behavior too, and the resolved spawn-gate
# binary decides the static stages' verdicts: both belong to the cache
# identity, so a gate-bin.sh edit or a different gate binary (the immutable
# controller's packaged bin, an injected SPAWN_GATE_BIN, or a freshly built
# dev target) must not reuse a base/listing cache entry computed by another.
# SPAWN_GATE_BIN was resolved and exported before the static stages above.
gate_bin_lib=$(dirname "$0")/gate-bin.sh
gate_key="$gate_key gate-bin-lib $(blob "$gate_bin_lib")"
gate_bin_sha=$(gate_binary_sha256 "$SPAWN_GATE_BIN") || {
    echo "gate: cannot sha256 the resolved spawn-gate binary: $SPAWN_GATE_BIN" >&2
    exit 3
}
case "$gate_bin_sha" in
'' | *[!0-9a-f]*)
    echo "gate: bad sha256 for resolved spawn-gate binary: $SPAWN_GATE_BIN" >&2
    exit 3
    ;;
esac
gate_key="$gate_key gate-bin-sha256 $gate_bin_sha"
# Deliberately NOT keyed on rsi/scenarios/protected: that list drives only
# the one-shot `static-check --stage paths --protected` rejection (a changed
# protected path fails the candidate before any objective runs); it never
# decides an objective's base result or the test listing. Hashing it into
# gate_key would invalidate every objective/listing cache on a protected-list
# edit (Codex R2 finding 12 conditioning note).
scenarios_key=$(cd "$scenarios" && find . -type f ! -path './protected' ! -path './retired-tests' ! -path './serial' \
    ! -path './quarantined' |
    grep -vE '^\./[^/]*\.sh$' | LC_ALL=C sort |
    while IFS= read -r file; do printf '%s %s\n' "$(blob "$file")" "$file"; done |
    sha256sum | cut -d' ' -f1)
# bind_fingerprint <dir>: what is installed in a bound directory (above).
bind_fingerprint() {
    bind_marked=""
    for bind_marker in .modules.yaml .pnpm/lock.yaml; do
        if [ -f "$1/$bind_marker" ]; then
            printf '%s %s\n' "$bind_marker" "$(blob "$1/$bind_marker")"
            bind_marked=1
        fi
    done
    [ -n "$bind_marked" ] ||
        printf 'listing %s\n' "$(find "$1" -printf '%P %y %s %T@ %l\n' 2>/dev/null | LC_ALL=C sort |
            sha256sum | cut -d' ' -f1)"
}
binds_key=none
if [ -f "$scenarios/bind" ]; then
    binds_key=$(while IFS= read -r path || [ -n "$path" ]; do
        case "$path" in '' | '#'*) continue ;; esac
        printf '%s\n%s\n' "$path" "$(bind_fingerprint "$path")"
    done <"$scenarios/bind" | sha256sum | cut -d' ' -f1)
fi
# named_by <file>: the paths a file names on its code lines, one per line
# (see above). Comments do not count: this file's own comments name
# scripts/blackbox, and a scenario that mentions the gate would otherwise
# key every black-box suite.
named_by() {
    sed -e 's/^[[:space:]]*#.*//' -e 's/[[:space:]]#.*//' "$1" 2>/dev/null >"$work/deps.code" || :
    grep -oE 'scripts/[A-Za-z0-9_./-]*[A-Za-z0-9_-]' "$work/deps.code" | sed "s|^|$controller/|" || true
    grep -oE '[A-Za-z0-9_-]+\.sh' "$work/deps.code" | while IFS= read -r name; do
        [ ! -f "$scenarios/$name" ] || printf '%s\n' "$scenarios/$name"
    done
    # scripts/ as a bare directory, or a scripts/ path that goes on in a
    # variable: what it reaches cannot be read off the text.
    if grep -qE 'scripts/?([^A-Za-z0-9_./-]|$)|scripts/[A-Za-z0-9_./-]*[$`{]' "$work/deps.code"; then
        printf '%s\n' "$controller/scripts"
    fi
}
# depends_on <scenario>: `<blob> <path>` (or `missing <path>`) of the
# scenario and everything it names, transitively, sorted.
depends_on() {
    printf '%s\n' "$1" >"$work/deps.files"
    while :; do
        while IFS= read -r file; do
            [ -f "$file" ] && named_by "$file"
        done <"$work/deps.files" | while IFS= read -r path; do
            if [ -d "$path" ]; then find "$path" -type f; else printf '%s\n' "$path"; fi
        done | cat "$work/deps.files" - | LC_ALL=C sort -u >"$work/deps.next"
        cmp -s "$work/deps.next" "$work/deps.files" && break
        mv "$work/deps.next" "$work/deps.files"
    done
    # Named relative to the scenarios directory or the controller: content
    # decides, not where the checkout lies.
    while IFS= read -r file; do
        name=${file#"$scenarios"/}
        [ "$name" != "$file" ] || name=${file#"$controller"/}
        if [ -f "$file" ]; then printf '%s %s\n' "$(blob "$file")" "$name"; else printf 'missing %s\n' "$name"; fi
    done <"$work/deps.files" | LC_ALL=C sort
}
# toolchain_probe <tree> <file>: the tools the scenarios run, asked in the
# sandbox inside <tree> (its rust-toolchain.toml picks the Rust toolchain),
# with the server's version, into <file>; prints the file's sha256.
toolchain_probe() {
    # The server's version through libpq's variables (pg-url.sh), never a
    # URL on psql's command line: it holds the password.
    sandbox "$1" sh -c '
        for tool in "rustc -vV" "cargo -V" "node --version" "psql -V" "git --version" \
            "python3 -V" "jq --version"; do
            $tool 2>&1
            echo "${tool%% *}: $?"
        done
        if [ -z "${SPAWN_TEST_DATABASE_URL-}" ]; then
            echo "server: none"
        elif [ -f "$1" ] && . "$1" && pg_url_export "$SPAWN_TEST_DATABASE_URL"; then
            PGDATABASE=$pg_url_database PGCONNECT_TIMEOUT=10 psql -XtAc "show server_version_num" 2>&1
            echo "server: $?"
        else
            echo "server: unreadable"
        fi' toolchain "$gate_scripts/pg-url.sh" >"$2" 2>&1 || true
    # A probe that never ran would key the base cache by bwrap's message.
    if [ -s "$work/sandbox-never-started" ]; then sandbox_fault "$work/sandbox-never-started" toolchain; fi
    [ -z "$gate_pg_id" ] || echo "server: the gate's own, $gate_pg_kind $gate_pg_id" >>"$2"
    sha256sum <"$2" | cut -d' ' -f1
}
# The base's toolchain, asked once, when the first objective needs a key.
toolchain_key=""
toolchain() {
    [ -z "$toolchain_key" ] || return 0
    toolchain_key=$(toolchain_probe "$work/baseline" "$work/toolchain")
    echo "| base cache: toolchain $(sed -n 's/^release: /rustc /p' "$work/toolchain" | head -n 1)" \
        "$(sed -n 's/^\(cargo [^ ]*\).*/\1/p' "$work/toolchain" | head -n 1)" \
        "$(sed -n 's/^\(psql\) (PostgreSQL) \([^ ]*\).*/\1 \2/p' "$work/toolchain" | head -n 1)" \
        "$(toolchain_server)"
}
# toolchain_server: what the probe saw of the test server, as one phrase:
# its version, "none" only when the gate had no test database, "unreadable"
# when the gate's own pg-url.sh was not visible in the sandbox, or
# "unreachable" with psql's status and first line — never "none" for a
# server the gate runs (2026-11-09: Supply PA's gate said "server none"
# beside its own server, because the probe could not read pg-url.sh).
toolchain_server() {
    tc_version=$(sed -n 's/^\([0-9]\{5,6\}\)$/\1/p' "$work/toolchain" | head -n 1)
    tc_status=$(sed -n -E 's/^server: (none|unreadable|[0-9]+)$/\1/p' "$work/toolchain" | head -n 1)
    if [ -n "$tc_version" ]; then
        printf 'server %s' "$tc_version"
    elif [ "$tc_status" = none ]; then
        printf 'server none'
    elif [ "$tc_status" = unreadable ]; then
        printf "server unreadable (the gate's pg-url.sh is not visible in the sandbox)"
    else
        tc_said=$(awk '/^jq: [0-9]+$/ { after = 1; next } after && !/^server: / { print; exit }' \
            "$work/toolchain" | cut -c1-160)
        printf 'server unreachable: psql exit %s%s' "${tc_status:-unknown}" "${tc_said:+ ($tc_said)}"
    fi
}
# entry_read <entry>: solved, unsolved or cannot_judge (see "A scenario
# that cannot be judged here"), as the entry holds it; nothing for an entry
# that is missing, unreadable, or holds anything else. A seeded entry
# ("Seeds from the accepting gate", below) is `solved` and a second line,
# `seeded-by-gate <candidate commit> at <UTC time>`. A solved entry of either
# kind may end with `binary <sha256>`, the binary its run ran ("The base
# cache"), and then this prints `solved <sha256>`: one read of the file, so
# the result and the binary are never two entries'. Nothing else.
entry_read() {
    entry_held="" entry_bin=""
    if [ -e "$1" ] || [ -L "$1" ]; then
        entry_held=$(cat -- "$1" 2>/dev/null) || entry_held=""
    fi
    entry_last=${entry_held##*
}
    case "$entry_last" in
    "binary "*)
        # Only whole, last, and under a solved result.
        if [ "$entry_last" != "$entry_held" ] &&
            printf '%s\n' "$entry_last" | grep -qE '^binary [0-9a-f]{64}$'; then
            entry_bin=" ${entry_last#binary }"
            entry_held=${entry_held%
*}
            case "$entry_held" in
            solved | "solved
seeded-by-gate "*) ;;
            *) entry_held="" ;;
            esac
        else
            entry_held=""
        fi
        ;;
    esac
    case "$entry_held" in
    solved) printf 'solved%s' "$entry_bin" ;;
    unsolved | cannot_judge) printf '%s' "$entry_held" ;;
    "solved
seeded-by-gate "*)
        if [ "$(printf '%s\n' "$entry_held" | wc -l)" -eq 2 ] &&
            printf '%s\n' "$entry_held" | sed -n 2p |
            grep -qE '^seeded-by-gate [0-9a-f]{40} at [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$'; then
            printf 'solved%s' "$entry_bin"
        fi
        ;;
    esac
}
# entry_result <entry>: the result alone.
entry_result() {
    entry_said=$(entry_read "$1")
    printf '%s' "${entry_said%% *}"
}
# entry_origin <entry>: the seed line of a seeded entry, or nothing.
entry_origin() {
    sed -n '2s/^seeded-by-gate \([0-9a-f]\{40\}\) at \(.*\)$/seeded by the gate of \1 at \2/p' -- "$1" 2>/dev/null || :
}
# base_job <job>: the base's result for one objective, in the background,
# under its key's lock (above); <job>/entry is its cache entry. A completed
# run, and only one, writes the entry. One that cannot be written costs the
# next gate a run, not this one its verdict.
base_job() {
    job=$1 job_part=0
    objective=$(cat "$job/scenario")
    entry=$(cat "$job/entry")
    name=$(basename "$objective")
    slot_kept="" result=""
    if command -v flock >/dev/null 2>&1 &&
        { command exec 8>>"$entry.lock"; } 2>/dev/null; then
        if [ "$slot_priority" = low ] && [ "$gate_slots" -gt 0 ]; then
            # A low claimant takes its slot before the key's lock, and the
            # lock only without waiting, then keeps both for its runs: it
            # never waits for a slot while holding a key a gate may be
            # waiting on (that gate would wait out the warm's whole slot
            # wait, silently). A gate holding the key while it waits for a
            # slot is no inversion: no warm scans while a gate waits.
            while :; do
                slot_claim "$job" || return 0
                if flock -n 8; then
                    slot_kept=1
                    break
                fi
                slot_release
                if [ -n "$base_only" ]; then
                    # Another gate judges this key and writes its entry: a
                    # warm has nothing to add.
                    job_say "| == base: $name: skipped (another gate is judging it; that gate writes the entry)"
                    job_done skipped
                    return 0
                fi
                # A whole gate needs the result: it waits for the key
                # holding no slot, and reads the entry the other gate left.
                flock 8
                base_job_read
                [ -z "$result" ] || break
                flock -u 8
            done
        else
            flock 8
        fi
        [ -n "$result" ] || base_job_read
        if [ -n "$result" ]; then
            base_job_release
            touch -c -- "$entry" 2>/dev/null || :
            job_say "| == base: $name: $result (cached: another gate judged it meanwhile)"
            job_done cached "$result"
            return 0
        fi
    fi
    run_name="base: $name"
    job_say "| == $run_name"
    run_at=$(stage_now)
    first=0
    job_run "$job" 1 "$work/baseline" "$objective" || first=$?
    [ ! -e "$job/slot-waited" ] || return 0
    base_never_started && return 0
    job_output 1
    result=""
    case "$first" in
    0) result=solved ;;
    1)
        job_stage "$(($(stage_now) - run_at))" "exit 1" "$run_name"
        run_name="base: $name again (unsolved needs two runs that agree)"
        job_say "| == $run_name"
        run_at=$(stage_now)
        again=0
        job_run "$job" 2 "$work/baseline" "$objective" || again=$?
        [ ! -e "$job/slot-waited" ] || return 0
        base_never_started && return 0
        job_output 2
        [ "$again" -eq 1 ] && result=unsolved
        first="1, then $again"
        ;;
    6)
        # The scenario says the host cannot judge it here (see "A scenario
        # that cannot be judged here"): a fact about the host, the same on
        # every run, so it is not run again. It is not unsolved either: the
        # candidate's own run of it is not a regression (below).
        job_stage "$(($(stage_now) - run_at))" "cannot judge" "$run_name"
        result=cannot_judge
        ;;
    esac
    if [ -z "$result" ]; then
        printf '%s\n' "$first" >"$job/runs"
                # A base that disagrees with itself (1, then 0) keeps objective 033's
        # statement and exit 4: base_printed exits with that pair below, and
        # crates/spawn-cli/src/gate/failure.rs records it `host_fault` with evidence `base_disagrees`.
        # Any other harness error on the base is exit 6 with its fact
        # (`host_fault` in base_printed): a base-only host fault that counts
        # toward no halt.
        if [ "$first" = "1, then 0" ]; then
            job_say "| $name exited $first on the base: a harness error, not a verdict; the gate aborts"
        else
            job_say "| $name exited $first on the base: a harness error, not a verdict on the candidate"
        fi
        job_stage "$(($(stage_now) - run_at))" aborted "$run_name"
        job_done abort
        base_job_release
        return 0
    fi
    # A solved result names the binary it was taken on ("The base cache"):
    # the base's `spawn` as its build left it, when it is that still. One
    # that changed under the run (the tree is the run's to write) is named
    # by nothing, so nothing is reused from this result.
    entry_text=$result
    if [ "$result" = solved ]; then
        base_bin=$(cat "$work/base-binary" 2>/dev/null) || base_bin=""
        if [ -n "$base_bin" ] && [ "$(binary_hash "$work/baseline")" = "$base_bin" ]; then
            entry_text="solved
binary $base_bin"
            printf '%s\n' "$base_bin" >"$job/binary"
        fi
    fi
    if [ -d "$entry" ] && [ ! -L "$entry" ]; then rm -rf -- "$entry"; fi
    if ! { printf '%s\n' "$entry_text" >"$entry.$$" && mv -fT -- "$entry.$$" "$entry"; } 2>/dev/null; then
        rm -f -- "$entry.$$"
        job_say "| base cache: could not write the entry of $name"
    fi
    job_say "| == base: $name: $result"
    job_stage "$(($(stage_now) - run_at))" "$result" "$run_name"
    job_done "$result"
    base_job_release
}
# base_job_read: the entry's result (`result`), and the binary a solved one
# names, kept in <job>/binary for base_printed.
base_job_read() {
    base_held=$(entry_read "$entry")
    result=${base_held%% *}
    case "$base_held" in "solved "*) printf '%s\n' "${base_held#solved }" >"$job/binary" ;; esac
}
# base_never_started: the run's sandbox never started its command
# (sandbox_never): no result, so no cache entry; base_printed states the
# fact. 0 when so.
base_never_started() {
    [ -s "$job/never-started" ] || return 1
    job_say "| == base: $name: its sandbox never started it; no result, nothing cached"
    job_done abort
    base_job_release
    return 0
}
# base_job_release: the slot a low claimant kept for its runs (above), let go
# when the job is done. The job's subshell exiting would drop it too; this
# says so where it happens.
base_job_release() {
    [ -z "$slot_kept" ] || { slot_kept=""; slot_release; }
}
# base_finished <job> <n>: an abort needs no run after it.
base_finished() {
    case "$(cat "$1/result")" in abort | error) [ "$2" -ge "$jobs_stop" ] || jobs_stop=$2 ;; esac
}
# base_printed <job> <n>: its block, and its result on record.
base_printed() {
    job_print "$1"
    printed_name=$(basename "$(cat "$1/scenario")")
    # shellcheck disable=SC2046 # the result's words
    set -- "$1" $(cat "$1/result")
    if [ -e "$1/slot-waited" ]; then slot_no_room "$1"; fi
    if [ -s "$1/never-started" ]; then sandbox_fault "$1/never-started" "$printed_name"; fi
    case "$2" in
    cached)
        from_cache="$from_cache $printed_name"
        result=$3
        base_how="an entry of the base cache, which a run wrote"
        ;;
    solved | unsolved | cannot_judge)
        run_on_base="$run_on_base $printed_name"
        result=$2
        base_how="a run in this gate"
        ;;
    skipped)
        # A warm's key another gate was judging (base_job): that gate
        # writes the entry; this run has no result of it.
        skipped_on_base="$skipped_on_base $printed_name"
        return 0
        ;;
    abort)
        phase_time base
        # Objective 033: a base that disagrees with itself is stated by the
        # gate's own pair and exit 4 (crates/spawn-cli/src/gate/disagree.rs `base_disagrees`), never by the
        # host fact too: one run is one record.
        if [ "$(cat "$1/runs" 2>/dev/null)" = "1, then 0" ]; then
            exit 4
        fi
        host_fault "$printed_name" base "$(cat "$1/runs" 2>/dev/null)" \
            "$printed_name exited $(cat "$1/runs" 2>/dev/null) on the base, before any candidate code ran: a host or harness fault, not a verdict on the candidate"
        ;;
    *)
        phase_time base
        echo "| $printed_name: the gate could not run it on the base; the gate aborts"
        exit 4
        ;;
    esac
    printf '%s|%s\n' "$result" "$(cat "$1/scenario")" >>"$work/base-results"
    case "$result" in
    solved)
        solved_note "$(cat "$1/scenario")" "$(cat "$1/solved-key" 2>/dev/null)"
        # The binary this result was taken on and where the result is from,
        # for a reuse of it on the candidate (reuse_plan).
        if [ -s "$1/binary" ]; then
            printf '%s|%s|%s\n' "$(cat "$1/binary")" "$base_how" "$(cat "$1/scenario")" >>"$work/base-binaries"
        fi
        ;;
    unsolved)
        red_at=$(main_red_of "$(cat "$1/scenario")" "$(cat "$1/solved-key" 2>/dev/null)")
        if [ -n "$red_at" ]; then
            echo "| main red: $printed_name was solved on $(printf '%s' "$red_at" | cut -c1-12)," \
                "an ancestor of this base, by this very scenario, and is unsolved on the base" \
                "$(printf '%s' "$base_commit" | cut -c1-12): something that landed or was pushed since broke it"
            printf '%s\n' "$printed_name" >>"$work/list-red-scenarios"
        fi
        ;;
    esac
}
# solved_note <scenario> <key>: this base solved it, on record for
# main_red_of ("Main red on a scenario"), with what decided the result but
# the base (<key>: objective_key without the commit). Nothing without a key
# (a task scenario outside the scenarios directory). Once per base and key;
# the oldest lines go past 50. Written whole and renamed, so a reader never
# sees half a file; two gates writing at once lose a line at worst, never
# the file.
solved_note() {
    [ -n "$solved_dir" ] && [ -n "$2" ] || return 0
    solved_file=$solved_dir/$(basename "$1")
    solved_line="$base_commit $2"
    grep -qxF -- "$solved_line" "$solved_file" 2>/dev/null && return 0
    if ! { { tail -n 49 "$solved_file" 2>/dev/null || :; printf '%s\n' "$solved_line"; } >"$solved_file.$$" &&
        mv -f -- "$solved_file.$$" "$solved_file"; } 2>/dev/null; then
        rm -f -- "$solved_file.$$"
    fi
}
# main_red_of <scenario> <key>: the newest ancestor of this base (not the
# base itself) on which the scenario was solved with everything else that
# decides its result the same (<key>: the scenario's blob, the gate, the
# toolchain, the scenarios directory's other files, the binds, the files it
# names); nothing when there is none, or without a key.
main_red_of() {
    [ -n "$solved_dir" ] && [ -n "$2" ] && [ -f "$solved_dir/$(basename "$1")" ] || return 0
    red_key=$2
    tac -- "$solved_dir/$(basename "$1")" | while read -r red_commit red_was; do
        [ "$red_was" = "$red_key" ] && [ "$red_commit" != "$base_commit" ] || continue
        if git --git-dir="$repo" merge-base --is-ancestor "$red_commit" "$base_commit" 2>/dev/null; then
            printf '%s\n' "$red_commit"
            break
        fi
    done
}

# objective_key <commit> <toolchain key> <objective>: the key of the
# objective's result on <commit> as a base ("The base cache" above). Not to
# be run in parallel: depends_on writes $work/deps.files. The length-free
# legacy envelope is reproduced byte-for-byte by `spawn-gate cache-key
# --shell objective`; the scenario argument is the git blob id the old
# `blob` helper printed, and the transitive dependency listing is passed as
# the raw stdout bytes of depends_on via a file.
objective_key() {
    depends_on "$3" >"$work/deps.key.lines"
    gate_ensure_bin
    if runs_alone "$3"; then
        "$SPAWN_GATE_BIN" cache-key --shell objective \
            --base "$1" \
            --scenario-blob "$(blob "$3")" \
            --gate-key "$gate_key" \
            --toolchain-key "$2" \
            --scenarios-key "$scenarios_key" \
            --binds-key "$binds_key" \
            --runs-alone \
            --deps-file "$work/deps.key.lines"
    else
        "$SPAWN_GATE_BIN" cache-key --shell objective \
            --base "$1" \
            --scenario-blob "$(blob "$3")" \
            --gate-key "$gate_key" \
            --toolchain-key "$2" \
            --scenarios-key "$scenarios_key" \
            --binds-key "$binds_key" \
            --deps-file "$work/deps.key.lines"
    fi
}

# not_a_regression <scenario>: 0 for a scenario no gate runs but as its own
# task's: a ratchet (`# rsi: ratchet`, it compares against the base) or a
# task-only one (`# rsi: task-only`, a gate cannot judge it: see the header).
not_a_regression() {
    grep -qE '^# rsi: (ratchet|task-only)' "$1"
}

# Preflight (see the header). declared <word> <file>: the words of the
# file's `# <word>: ...` lines, one per line. A comment, so the gate reads
# it and never runs the file; anywhere in it, like `# rsi: ratchet`.
declared() {
    sed -n "s/^# $1:[[:space:]]*//p" "$2" | tr -s ' \t' '\n\n' | grep . || true
}
# Every scenario this gate would run (a warm: the objectives alone), with
# what it declares: `<scenario> <prerequisite>` a line. A word that is none
# of the three forms is the owner's to correct (exit 3), like a `bind` line
# that names no directory: the gate does not guess what was meant.
: >"$work/needs"
if [ -z "$base_keys_only" ]; then
    for needy in ${scenario:+"$scenario"} "$scenarios"/*.sh; do
        [ -f "$needy" ] || continue
        if [ "$needy" != "$scenario" ]; then
            not_a_regression "$needy" && continue
            is_quarantined "$needy" && continue
            if [ -n "$base_only" ]; then
                case "$(basename "$needy")" in *[!0-9].sh | .sh) continue ;; esac
            fi
        fi
        for need in $(declared needs "$needy"); do
            case "$need" in
            *[!A-Za-z0-9_./:+@-]* | tool: | controller: | tool:*/* | controller:/* | *..*) need_form="" ;;
            tool:* | controller:* | /*) need_form=1 ;;
            *) need_form="" ;;
            esac
            if [ -z "$need_form" ]; then
                echo "gate: $needy: \`# needs: $need\` is not controller:<path>, tool:<name> or an absolute path" >&2
                exit 3
            fi
            printf '%s %s\n' "$(basename "$needy")" "$need" >>"$work/needs"
        done
    done
fi
if [ -s "$work/needs" ]; then
    # One sandbox for all of them, an empty directory its tree: what it
    # shows of the host is what a scenario's sandbox shows (the same binds
    # and masks; a scenario's adds only the trees). The words hold no
    # blank and no pattern character (above), so they are passed as they
    # are.
    mkdir "$work/preflight"
    preflight_rc=0
    # shellcheck disable=SC2016,SC2046 # expanded inside the sandbox; one word each
    sandbox "$work/preflight" sh -c '
        controller=$1
        shift
        for need in "$@"; do
            case "$need" in
            tool:*) command -v "${need#tool:}" >/dev/null 2>&1 || echo "$need" ;;
            controller:*) [ -e "$controller/${need#controller:}" ] || echo "$need" ;;
            *) [ -e "$need" ] || echo "$need" ;;
            esac
        done' preflight "$controller" $(cut -d' ' -f2 "$work/needs" | LC_ALL=C sort -u) \
        >"$work/needs.missing" 2>"$work/needs.log" || preflight_rc=$?
    # A preflight that never ran found nothing missing.
    if [ -s "$work/sandbox-never-started" ]; then sandbox_fault "$work/sandbox-never-started" preflight; fi
    if [ "$preflight_rc" -ne 0 ]; then
        bar '| preflight: ' "$work/needs.log" | tail -n 5
        echo "gate: the preflight could not ask for the scenarios' prerequisites (exit $preflight_rc)" >&2
        exit 3
    fi
    # Each scenario and what it lacks, in the scenario order; the fact
    # names the first.
    awk 'FNR == NR { missing[$0] = 1; next } $2 in missing' "$work/needs.missing" "$work/needs" \
        >"$work/needs.lacking"
    if [ -s "$work/needs.lacking" ]; then
        while read -r needy need; do
            case "$need" in
            controller:*) need_where=" ($controller/${need#controller:})" ;;
            *) need_where="" ;;
            esac
            echo "| preflight: $needy needs $need$need_where, which the sandbox does not show"
            # And once more as a scenario says it, which is the only form
            # the integrator quotes as the cause (integrate.rs
            # cannot_judge_cause: a line outside any block that begins
            # with the scenario's name up to its first dot and says "cannot
            # judge"). Without it the record read "the gate's log gives no
            # cause", the kind that sent task 208's supervisor after a
            # cause nobody had seen (rev-f N1 on gate-fast).
            echo "| ${needy%%.*}: cannot judge here: the sandbox does not show $need$need_where"
        done <"$work/needs.lacking"
        echo "| preflight: a prerequisite is missing on this host: no build and no scenario was started;" \
            "a fact about the host, not a verdict on the candidate"
        [ -z "$base_only" ] || exit 4
        read -r needy need <"$work/needs.lacking"
        cannot_judge "$needy" "none: a prerequisite is missing" "$need"
    fi
    echo "| preflight: nothing missing (prerequisites declared:" \
        "$(cut -d' ' -f2 "$work/needs" | LC_ALL=C sort -u | grep -c .), by scenarios:" \
        "$(cut -d' ' -f1 "$work/needs" | LC_ALL=C sort -u | grep -c .))"
fi

# The base phase: every objective's key (and its result, when the cache
# has it), then one build of the base for those it has not, then their runs.
: >"$work/base-results"
: >"$work/base-binaries"
: >"$work/base-keys"
from_cache=""
run_on_base=""
skipped_on_base=""
mkdir -p "$jobs_dir"
base_count=0
base_misses=0
for objective in "$scenarios"/*.sh ${scenario:+"$scenario"}; do
    [ -f "$objective" ] || continue
    if [ "$objective" != "$scenario" ]; then
        case "$(basename "$objective")" in *[!0-9].sh | .sh) continue ;; esac
        not_a_regression "$objective" && continue
        is_quarantined "$objective" && continue
    fi
    grep -qxF "$objective" "$work/base-results.seen" 2>/dev/null && continue
    printf '%s\n' "$objective" >>"$work/base-results.seen"
    objective_name=$(basename "$objective")
    toolchain
    key=$(objective_key "$base_commit" "$toolchain_key" "$objective")
    entry=$base_cache/$key
    if [ -n "$base_keys_only" ]; then
        printf 'key %s %s\n' "$objective_name" "$key" >>"$work/base-keys"
    fi
    base_count=$((base_count + 1))
    job=$jobs_dir/base.$base_count
    mkdir "$job"
    printf '%s\n' "$objective" >"$job/scenario"
    printf '%s\n' "$entry" >"$job/entry"
    # What decides the result but the base ("Main red on a scenario"): the
    # same key with no commit in it. Only the scenarios directory's own:
    # a task scenario kept elsewhere is judged by its own task's gates only,
    # so no other gate could ever see it green again.
    if [ "$(dirname "$objective")" = "$scenarios" ]; then
        objective_key - "$toolchain_key" "$objective" >"$job/solved-key"
    fi
    if runs_alone "$objective"; then : >"$job/alone"; fi
    held=$(entry_read "$entry")
    result=${held%% *}
    if [ -z "$result" ] && { [ -e "$entry" ] || [ -L "$entry" ]; }; then
        echo "| == base: $objective_name: its cache entry cannot be read; judged again" >"$job/text.0"
    fi
    if [ -n "$result" ]; then
        # A used entry stays: maintenance removes the ones untouched.
        touch -c -- "$entry" 2>/dev/null || :
        origin=$(entry_origin "$entry")
        echo "| == base: $objective_name: $result (cached${origin:+, $origin})" >"$job/text.0"
        printf 'text %s\n' "$job/text.0" >"$job/events"
        echo "cached $result" >"$job/result"
        # The binary a solved entry names (entry_read), for base_printed.
        case "$held" in "solved "*) printf '%s\n' "${held#solved }" >"$job/binary" ;; esac
    else
        base_misses=$((base_misses + 1))
    fi
done
# Base keys: the keys the base phase would use, and nothing else. The
# timing line is the trap's; a reader of the keys gets them alone.
if [ -n "$base_keys_only" ]; then
    times_said=1
    LC_ALL=C sort "$work/base-keys"
    exit 0
fi
if [ "$base_misses" -gt 0 ]; then
    section "base: build"
    base_build_rc=0
    build "$work/baseline" || base_build_rc=$?
    if [ "$base_build_rc" -ne 0 ]; then
        if [ "$base_build_rc" -eq 127 ]; then
            echo "gate: trusted base build exited 127 (missing host toolchain in sandbox); failing as host fault" >&2
            exit 3
        fi
        # A host ENOSPC in the trusted base build's compiler/linker output is
        # no verdict on the base (the full tmpfs slot, e.g. the cold-base
        # concurrent builds): exit 5 with the no-room fact instead of a false
        # "base does not build" rejection.
        no_room_enospc trusted "$work" "$work/build.log" || verdict rejected "base does not build"
        exit 0
    fi
    if ! snapshot_bin "$work/baseline"; then
        echo "gate: cannot copy the base's spawn for its scenarios" >&2
        exit 3
    fi
    # What the base's runs run, hashed before the first of them (base_job
    # writes it beside each solved result).
    binary_hash "$work/baseline" >"$work/base-binary"
    : >"$work/base-built"
    stage_close ok
fi
# What the listing runs: cargo's arguments and libtest's (and `--ignored`
# for the second pass). Both are in the base listing's cache key below.
listing_cargo='test --quiet --workspace'
listing_libtest='--list --format terse'
# runnable_tests <writable dir> <tree> <target dir> <names file>: how many
# tests cargo runs in the tree, from inside the sandbox: libtest's
# `<name>: test` lines of `--list`, minus those of `--list --ignored`. Their
# names go to <names file>, sorted, one line per test (a name two test
# binaries share is there twice), a doctest's ` (line N)` dropped so that
# an edit above it does not rename it. Its scratch is beside <names file>
# and its cargo lines go to $tests_log, so the base's listing (a job beside
# the candidate's runs, below) and the candidate's never share a file.
tests_log=$work/tests.log
runnable_tests() {
    list_dir=$1
    list_tree=$2
    list_target=$3
    list_names=$4
    for list_mode in all ignored; do
        # shellcheck disable=SC2086 # $listing_libtest: fixed words, no globs
        set -- $listing_libtest
        [ "$list_mode" = ignored ] && set -- "$@" --ignored
        # shellcheck disable=SC2086 # $listing_cargo: fixed words, no globs
        sandbox "$list_dir" env CARGO_TARGET_DIR="$list_target" ${gate_build_jobs:+"CARGO_BUILD_JOBS=$gate_build_jobs"} \
            cargo $listing_cargo \
            --manifest-path "$list_tree/Cargo.toml" -- "$@" \
            >"$list_names.listed.$list_mode" 2>>"$tests_log" || return 1
        sed -n 's/: test$//p' "$list_names.listed.$list_mode" | sed -E 's/ \(line [0-9]+\)$//' |
            LC_ALL=C sort >"$list_names.$list_mode"
    done
    LC_ALL=C comm -23 "$list_names.all" "$list_names.ignored" >"$list_names"
    grep -c . "$list_names" || true
}

# The base's test listing and its cache (used by the warm below and by
# "tests: what cargo runs" further down).
#
# The base's listing is cached: every gate on one main lists the same base,
# and building the base's test binaries for it is most of this stage (37-55
# s a gate, 287 s under load). The entry is a 64-hex file in $base_cache
# (which the sandbox never sees, so no candidate code can write one), named
# by sha256 of everything that decides the listing (listing_key):
# - the base commit, and its tree and Cargo.lock as git ids;
# - the toolchain as the sandbox runs it: `rustc -vV` (version, commit,
#   host triple, LLVM) and `cargo -V`;
# - the sandbox's whole environment but its database URL (PATH, CARGO_HOME,
#   RUSTUP_HOME, LANG; no RUSTFLAGS or CARGO_BUILD_TARGET reaches it, and one
#   that did would be here);
# - cargo's and libtest's arguments ($listing_cargo, $listing_libtest; no
#   features or target flags are passed);
# - the gate (gate_key).
# The entry's first line names its key, the second is `runnable <N>`, then
# the N names. It is written only after a base listing that completed, to a
# temporary file renamed into place, so four gates at once write whole
# entries. Anything else is a miss, said with its reason (none, unreadable,
# empty, another version, another key, a count that is not its names'), and listed
# again and rewritten. A warm (--base-only) lists and caches it too, so
# the first gate on a new main finds it. A hit touches the entry; spawn-maintenance removes it
# with the base results when no gate has used it for 14 days. Nothing else
# uses the base's test build ($work/base-target is the listing's alone). The
# candidate is always listed.
listing_probe() {
    sandbox "$work/base-target" sh -c '
        rustc -vV 2>&1; echo "rustc: $?"
        cargo -V 2>&1; echo "cargo: $?"
        env | grep -vE "^(SPAWN_TEST_DATABASE_URL|PWD|OLDPWD|SHLVL|_)=" | LC_ALL=C sort' \
        >"$work/listing-probe" 2>&1 || true
    if [ -s "$work/sandbox-never-started" ]; then sandbox_fault "$work/sandbox-never-started" toolchain; fi
}
listing_key() {
    listing_probe
    listing_tree=$(git --git-dir="$repo" rev-parse "$base_commit^{tree}")
    listing_lock=$(git --git-dir="$repo" rev-parse --verify --quiet "$base_commit:Cargo.lock" || echo none)
    gate_ensure_bin
    # The exact legacy listing envelope (header, commits/tree/lock, cargo
    # args, gate key, raw probe capture) is hashed by the Rust port.
    "$SPAWN_GATE_BIN" cache-key --shell listing \
        --base "$base_commit" \
        --tree "$listing_tree" \
        --lock "$listing_lock" \
        --cargo-args "$listing_cargo" \
        --libtest-args "$listing_libtest" \
        --gate-key "$gate_key" \
        --probe-file "$work/listing-probe"
}
# listing_read <entry> <names file>: for a whole entry of this key, its
# count in $listing_count and its names into <names file>; otherwise fails
# with the reason in $listing_miss. (Not in a command substitution: the
# reason would stay in the subshell.)
listing_read() {
    listing_miss="none"
    [ -e "$1" ] || return 1
    listing_miss="unreadable"
    [ -r "$1" ] || return 1
    listing_miss="empty"
    [ -s "$1" ] || return 1
    listing_miss="unreadable"
    listing_head=$(head -n 2 -- "$1" 2>/dev/null) || return 1
    listing_first=$(printf '%s\n' "$listing_head" | sed -n 1p)
    case "$listing_first" in
    "spawn gate tests listing v1 "*) ;;
    *) listing_miss="another version"; return 1 ;;
    esac
    [ "${listing_first#spawn gate tests listing v1 }" = "${1##*/}" ] || { listing_miss="another key"; return 1; }
    listing_miss="a count that is not its names'"
    listing_count=$(printf '%s\n' "$listing_head" | sed -n 's/^runnable \([0-9][0-9]*\)$/\1/p')
    [ -n "$listing_count" ] || return 1
    tail -n +3 -- "$1" >"$2" 2>/dev/null || { listing_miss="unreadable"; return 1; }
    [ "$(grep -c . "$2" || true)" = "$listing_count" ] || return 1
    [ "$(wc -l <"$2")" = "$listing_count" ] || return 1
}
# base_listing_lookup: this base's entry ($listing_entry) read from the
# cache: 0 with $base_tests and $work/tests.base-names when it is whole,
# otherwise 1 with the miss said ($listing_miss).
base_listing_lookup() {
    mkdir -p "$work/base-target"
    listing_entry=$base_cache/$(listing_key)
    if listing_read "$listing_entry" "$work/tests.base-names"; then
        base_tests=$listing_count
        touch -c -- "$listing_entry" 2>/dev/null || :
        echo "| tests: the base's listing from the cache ($base_tests)"
        return 0
    fi
    echo "| tests: the base's listing is not in the cache ($listing_miss): listed now"
    return 1
}
# base_listing_make: the base listed now, $base_tests and
# $work/tests.base-names, and cached; fails when the base's tests do not
# build (cargo's lines in $tests_log). Its count goes through a file, not
# a command substitution, so that the listing's sandbox is a child of the
# shell that runs this (the listing job's, below, whose stop ends it).
base_listing_make() {
    : >"$tests_log"
    runnable_tests "$work/base-target" "$work/baseline" "$work/base-target" \
        "$work/tests.base-names" >"$work/tests.base-count" || return 1
    base_tests=$(cat "$work/tests.base-count")
    # A whole listing only: a count, and its names beside it.
    case $base_tests in '' | *[!0-9]*) return 1 ;; esac
    [ -f "$work/tests.base-names" ] || return 1
    # Into the cache: a whole entry or none. Never from a listing whose
    # sandbox did not start (its note decides, as for the base results).
    if [ ! -s "$work/sandbox-never-started" ] &&
        { printf 'spawn gate tests listing v1 %s\nrunnable %s\n' "${listing_entry##*/}" "$base_tests" &&
            cat "$work/tests.base-names"; } >"$listing_entry.$$" 2>/dev/null &&
        mv -f -- "$listing_entry.$$" "$listing_entry" 2>/dev/null; then
        echo "| tests: the base's listing, now in the cache ($base_tests)"
    else
        rm -f -- "$listing_entry.$$" 2>/dev/null || :
        echo "| tests: the base's listing was not cached"
    fi
}

# The base's listing as a job beside the runs (objective 161). On a miss it
# builds the base's test binaries, 12-259 s (median 135 s over 40 gates of
# 2026-11-13/14, against 8 s on a hit), which every scenario run used to
# wait for. Now:
# - a gate whose base listing misses lists the candidate as before and
#   makes the base's listing the first job of the candidate phase
#   (add_listing_job, listing_run, listing_printed): it claims a host
#   scenario slot like a run, starts with the task's scenario and
#   check-tests (after the serial list, which still runs alone), and is
#   judged first in the scenario order, as the listing was before any run:
#   a base whose tests do not build, or a candidate that runs fewer tests
#   or drops one by name, is the gate's verdict whatever a run says. The
#   other runs go on beside it; only their verdicts wait for it. Being
#   first, no failure stops it, so its entry is always written;
# - a warm (--base-only) starts it as its base runs start, not after them
#   (base_listing_start), so the first gate on a new main finds the entry
#   sooner. No slot: it is the warm's one compiler job (the base's build,
#   when there is one, has ended), beside its one run.
listing_job=""
base_listing_start() {
    listing_job=$jobs_dir/tests-listing
    mkdir -p "$listing_job"
    echo "| tests: the base's listing started, beside the base runs"
    (
        trap - EXIT HUP INT TERM
        tests_log=$listing_job/tests.log
        if base_listing_make; then
            printf 'ok %s\n' "$base_tests" >"$listing_job/result.tmp"
        else
            echo failed >"$listing_job/result.tmp"
        fi
        mv -f "$listing_job/result.tmp" "$listing_job/result"
    ) >"$listing_job/out" 2>&1 &
    printf '%s\n' "$!" >"$listing_job/job.pid"
}
# base_listing_wait: the warm's listing job ended, its lines said; 0 with
# $base_tests when it listed the base, 1 when the base's tests do not build.
base_listing_wait() {
    wait "$(cat "$listing_job/job.pid")" 2>/dev/null || :
    [ ! -s "$listing_job/out" ] || cat "$listing_job/out"
    lw_result=$(cat "$listing_job/result" 2>/dev/null || echo failed)
    case $lw_result in "ok "*) base_tests=${lw_result#ok }; return 0 ;; esac
    return 1
}

phase_start base
# A warm lists the base beside its runs (base_listing_start); a gate lists
# it later, beside the candidate's runs, and only on a miss.
if [ -n "$base_only" ] && [ -f "$work/baseline/Cargo.toml" ] && ! base_listing_lookup; then
    base_listing_start
fi
run_jobs base "$base_count" base_job base_finished base_printed
phase_time base
if [ -n "$from_cache$run_on_base" ]; then
    echo "| base results from the cache:${from_cache:- none}; run on the base:${run_on_base:- none}"
fi
# base_result <scenario>: solved, unsolved, or none (not judged on the base).
base_result() {
    awk -F'|' -v want="$1" '
        $2 == want { print $1; found = 1; exit }
        END { if (!found) print "none" }' "$work/base-results"
}

# Base only: the base's results are in the cache, for the gates that judge
# a candidate on this base next (the deploy starts one after it moves main:
# deploy/deploy.sh). No candidate, no verdict.
if [ -n "$base_only" ]; then
    # And the base's test listing, so the first gate on this main takes it
    # from the cache. The base is main's commit, listed in the sandbox like
    # a gate's base; a listing that fails or does not complete writes no
    # entry (base_listing_make), and the warm still exits 0: its results
    # stand. It started beside the base runs (base_listing_start); here the
    # warm waits for it.
    if [ -f "$work/baseline/Cargo.toml" ]; then
        section "base only: the base's test listing"
        if [ -n "$listing_job" ] && ! base_listing_wait; then
            echo "| base only: the base's tests do not build: no listing cached ($(tail -n 1 "$listing_job/tests.log" 2>/dev/null))"
        fi
        stage_close ok
    fi
    echo "| base only: $(grep -c . "$work/base-results" || true) results for the base $base_commit" \
        "are in the base cache $base_cache"
    [ -z "$skipped_on_base" ] ||
        echo "| base only: skipped, another gate was judging them:$skipped_on_base"
    exit 0
fi

if [ -n "$scenario" ] && [ "$(base_result "$scenario")" = solved ]; then
    verdict rejected "scenario already passes on the base"
    exit 0
fi

# base_ready: the base built and its spawn copied, once for the gate (a
# check's base run may be the first the gate needs, from several jobs at
# once: one builds while the others wait on its lock, which a killed job
# releases; without flock, as for the base cache's lock, they do not wait).
# 0 = ready.
base_ready() {
    if command -v flock >/dev/null 2>&1 && { command exec 7>>"$work/base-build.lock"; } 2>/dev/null; then
        flock 7
    fi
    if [ ! -e "$work/base-built" ]; then
        if build "$work/baseline" >"$work/base-build.out" 2>&1 &&
            snapshot_bin "$work/baseline" >>"$work/base-build.out" 2>&1; then
            : >"$work/base-built"
        else
            bar '| ' "$work/base-build.out" | tail -n 20 >>"$job/text.$job_part"
        fi
    fi
    exec 7>&-
    [ -e "$work/base-built" ]
}

# The check a source's red row names (SPAWN_GATE_BASE_CHECK: the integrator
# passes it for a red row whose main moved, design-main-red.md / issue #373),
# run on the base before any candidate code: passing, main is green on it
# again and the verdict says so (`base_check`); failing twice with the same
# failing tests, main is still red (main_red, exit 6), and no candidate is
# judged on it; anything else (once and then not, different tests, no room)
# is neither, said, and the gate judges the candidate as usual. Defense in
# depth: if SPAWN_GATE_RED_UNSOLVED=1 is set alongside (the integrator's
# matching-main probe contract never sets both, but a drifted environment or
# a node grant could), the alike base red is the diff baseline rather than a
# stop: note it and continue to the candidate under red-unsolved semantics.
base_check_passed=""
if [ -n "${SPAWN_GATE_BASE_CHECK-}" ]; then
    base_check_name=$SPAWN_GATE_BASE_CHECK
    case "$base_check_name" in
    check-*.sh) base_check_file=$scenarios/$base_check_name ;;
    *) base_check_file="" ;;
    esac
    case "$base_check_name" in */*) base_check_file="" ;; esac
    if [ -z "$base_check_file" ] || [ ! -f "$base_check_file" ]; then
        echo "| base check: $base_check_name is no check of this gate's: not run"
    else
        section "base: $base_check_name (main was red on it)"
        job=$jobs_dir/base-check
        mkdir -p "$job"
        job_part=0
        : >"$job/text.0"
        if ! base_ready; then
            cat "$job/text.0"
            echo "| base check: the base cannot be built to run $base_check_name: neither red nor green"
        else
            base_check_first=0
            job_run "$job" 1 "$work/baseline" "$base_check_file" || base_check_first=$?
            bar '| ' "$job/log.1" | tail -n 20
            # Outside run_jobs, so no printer reads the job's note of a
            # sandbox that never started (sandbox_never): read here, before
            # the status, which then says nothing. The base's tree: a host
            # fault before any candidate code ran (sandbox_fault).
            if [ -s "$job/never-started" ]; then sandbox_fault "$job/never-started" "$base_check_name"; fi
            if [ -e "$job/slot-waited" ]; then
                echo "| base check: no scenario slot for $base_check_name: neither red nor green"
            elif [ "$base_check_first" -eq 0 ]; then
                echo "| base check: $base_check_name passes on the base: main is green on it again"
                base_check_passed=$base_check_name
                # Said at once, in the integrator's file, so an exit with no
                # fact of its own (exit 3, a kill) still says it; every fact
                # written after keeps it.
                if [ -n "${SPAWN_GATE_VERDICT-}" ]; then
                    printf '{"base_check":"%s","base":"%s","candidate":"%s"}\n' \
                        "$base_check_passed" "$base_commit" "$candidate_commit" >"$SPAWN_GATE_VERDICT"
                fi
            else
                base_check_again=0
                job_run "$job" 2 "$work/baseline" "$base_check_file" || base_check_again=$?
                bar '| ' "$job/log.2" | tail -n 20
                if [ -s "$job/never-started" ]; then sandbox_fault "$job/never-started" "$base_check_name"; fi
                if [ ! -e "$job/slot-waited" ] && [ "$base_check_first" -eq 1 ] &&
                    [ "$base_check_again" -eq 1 ]; then
                    # P1-1: classify-failures shared has three meanings:
                    # rc0 = shared failures written (main red); rc1 = a valid
                    # empty intersection (the two runs are disjoint flakes);
                    # rc>=2 = classifier/IO failure — fail closed with rc3,
                    # never fall into the "neither red nor green" continue.
                    base_check_shared_rc=0
                    shared_failed "$job/out.1" "$job/out.2" "$job/main-red" ||
                        base_check_shared_rc=$?
                    if [ "$base_check_shared_rc" -eq 0 ]; then
                        if [ "${SPAWN_GATE_RED_UNSOLVED-}" = "1" ]; then
                            # Issue #373 defense: both flags present. The base red
                            # is the RED_UNSOLVED diff baseline; do not exit 6
                            # here — fall through to the candidate build and let
                            # the candidate-phase new_failures rule judge it.
                            echo "| base check: $base_check_name fails twice alike on the base, but SPAWN_GATE_RED_UNSOLVED=1 is set with SPAWN_GATE_BASE_CHECK: the base red is the diff baseline, not a stop; the candidate is judged under red-unsolved semantics"
                        else
                            main_red "$base_check_name" "$base_check_first, then $base_check_again on the base, before the candidate" "$job/main-red"
                        fi
                    elif [ "$base_check_shared_rc" -eq 1 ]; then
                        echo "| base check: $base_check_name exited $base_check_first, then $base_check_again on the base with disjoint failures: neither red nor green"
                    else
                        echo "gate: classify-failures shared failed for the base check $base_check_name (rc=$base_check_shared_rc); failing closed" >&2
                        exit 3
                    fi
                else
                    echo "| base check: $base_check_name exited $base_check_first, then $base_check_again on the base: neither red nor green"
                fi
            fi
        fi
        stage_close ok
        # job_run made this job's note the gate's: the gate's own again, so
        # what the sandbox fails to start from here on is noted where
        # verdict() reads it.
        sandbox_note=""
    fi
fi

section "candidate: build"
if ! build "$work/candidate"; then
    # ENOSPC while building the untrusted candidate is the host's room only
    # when an independent df probe confirms exhaustion; a forged signature in
    # candidate-controlled output falls through to the ordinary rejection.
    no_room_enospc candidate "$work" "$work/build.log" || verdict rejected "candidate does not build"
    exit 0
fi
if ! snapshot_bin "$work/candidate"; then
    echo "gate: cannot copy the candidate's spawn for its scenarios" >&2
    exit 3
fi
# What the candidate's build made, hashed now: the build hook runs no code of
# the candidate's (build scripts and proc-macros are refused above), and
# everything after this does (the test listing runs its test binaries, in a
# tree they may write). A reuse of the base's results stands on this hash,
# never on what the file holds later.
candidate_binary=$(binary_hash "$work/candidate")

# tests_judge: the base's runnable tests against the candidate's, by count
# and by name ($base_tests, $candidate_tests and their names files); a
# rejection ends the gate. Right after the candidate's listing on a cache
# hit; after the candidate's runs when the base's listing ran beside them.
tests_judge() {
    raw_dropped=$(LC_ALL=C comm -23 "$work/tests.base-names" "$work/tests.candidate-names")
    retired_dropped=0
    dropped=$raw_dropped
    # The owner retires tests with the features they removed: names listed in
    # `<scenarios-dir>/retired-tests` (one per line, `#` comments) may go,
    # lowering the runnable-test floor by the exact number of retired base
    # tests actually absent from the candidate.
    if [ -n "$raw_dropped" ] && [ -f "$scenarios/retired-tests" ]; then
        grep -v '^#' "$scenarios/retired-tests" | grep . | LC_ALL=C sort -u >"$work/tests.retired"
        retired_dropped=$(printf '%s\n' "$raw_dropped" | LC_ALL=C comm -12 - "$work/tests.retired" | grep -c . || true)
        dropped=$(printf '%s\n' "$raw_dropped" | LC_ALL=C comm -23 - "$work/tests.retired")
    fi
    effective_base_tests=$((base_tests - retired_dropped))
    if [ "$candidate_tests" -lt "$effective_base_tests" ]; then
        if [ "$retired_dropped" -gt 0 ]; then
            verdict rejected "candidate runs fewer tests ($effective_base_tests -> $candidate_tests; base $base_tests minus $retired_dropped retired)"
        else
            verdict rejected "candidate runs fewer tests ($base_tests -> $candidate_tests)"
        fi
        exit 0
    fi
    if [ -n "$dropped" ]; then
        echo "| base tests the candidate does not run by name: $(printf '%s\n' "$dropped" | head -n 20 | tr '\n' ' ')"
        # A retired-tests line that is a dropped test's last path component
        # only names nothing: the match is the whole name as cargo lists it
        # (batch 16: `a_judging_…` for `integrate::database_tests::a_judging_…`).
        near_miss=""
        if [ -s "$work/tests.retired" ]; then
            near_miss=$(printf '%s\n' "$dropped" | awk -F'::' '
                FNR == NR { if (index($0, "::") == 0) bare[$0] = 1; next }
                NF > 1 && ($NF in bare) { print $NF " names " $0 " only by its last component" }
            ' "$work/tests.retired" - | head -n 3)
        fi
        if [ -n "$near_miss" ]; then
            printf '%s\n' "$near_miss" | sed 's/^/| retired-tests: /; s/$/: write the whole name, as cargo lists it/'
        fi
        verdict rejected "candidate drops or renames base tests ($(printf '%s\n' "$dropped" | grep -c .): $(printf '%s\n' "$dropped" | head -n 3 | tr '\n' ' ' | sed 's/ $//'))${near_miss:+; retired-tests names it by its last component only: write the whole name, as cargo lists it}"
        exit 0
    fi
}

# The candidate may not run fewer tests than the base, nor stop running one
# of the base's by name. Read from what cargo runs, so a test deleted,
# ignored, commented out, left in a file no `mod` includes, or behind
# `#[cfg(any())]` is gone; one renamed or moved to another module path is
# gone too (its name is its module path; a move that keeps the path, the
# same `mod tests` in another file, keeps the name). The base tree stays
# read-only: its cargo writes to a target directory of its own. The
# candidate's target directory is the one check-tests reuses. What names
# cannot see: a test kept by name whose body no longer tests anything (the
# empty-body check above catches only an empty one), and one of two
# same-named tests in different crates traded for a third. A gate of a
# commit against itself (scripts/rsi/nightly.sh: main judged as its own
# candidate, one scenario at a time) has no diff to drop a test, and skips
# the listing: it compiles both trees' test binaries.
if [ -f "$work/baseline/Cargo.toml" ] && [ -f "$work/candidate/Cargo.toml" ] &&
    [ "$base_commit" != "$candidate_commit" ]; then
    section "tests: what cargo runs, base and candidate"
    listing_started=$(date +%s)
    tests_pending=""
    if ! base_listing_lookup; then
        # A miss: the base is listed as the candidate phase's first job,
        # beside its runs ("The base's listing as a job beside the runs").
        tests_pending=1
        echo "| tests: the base's listing runs beside the candidate's runs, in a host scenario slot; the verdict waits for it"
    fi
    : >"$tests_log"
    if ! candidate_tests=$(runnable_tests "$work/candidate" "$work/candidate" "$work/candidate/target" \
        "$work/tests.candidate-names"); then
        bar '| tests: ' "$tests_log" | tail -n 30
        # The listing compiles the untrusted candidate's test binaries; a
        # rustc/ld ENOSPC there is classified no_room only with independent
        # disk exhaustion proof (candidate code can print the signature).
        no_room_enospc candidate "$work" "$tests_log" || verdict rejected "candidate tests do not build"
        exit 0
    fi
    if [ -n "$tests_pending" ]; then
        echo "| tests: $candidate_tests on the candidate (listed in $(($(date +%s) - listing_started)) s); the base's count follows its listing"
    else
        echo "| tests cargo runs: $base_tests on the base, $candidate_tests on the candidate" \
            "(listed in $(($(date +%s) - listing_started)) s)"
        tests_judge
    fi
fi
# The candidate's scenarios, N at a time: the task scenario first, then
# check-tests.sh (the regression most often decisive, so a failure there
# stops the rest early), then every other but the ratchets, in order. The
# first failure in that order decides, as in the serial gate.
#
# Checks run twice. A `check-*` scenario holds for every tree, so one failing
# run is evidence of the candidate or of the host (a starved loop, a slow
# disk: task 127's 85-minute gate was rejected by one e2e run that the same
# tree passes). A failing check is run again on the candidate, in the same
# slot; failing twice, it is run once on the base, built for it if the base
# phase did not (every base result cached). The base run comes after
# candidate code ran on the shared test server, so it can only spare the
# candidate a rejection by aborting the gate, never accept it (the owner's
# own candidate apart, for a numbered scenario: "Three classes of a failing
# regression" in the header, whose runs are the block after the check's
# below):
# - passes the second time: a flake, not a regression (said in the log);
# - fails twice, passes on the base: a regression, rejected as before;
# - fails twice and on the base: no verdict on the candidate, a host or
#   harness fault: exit 6 with its fact (`host_fault` above), as for a
#   harness error on the base, and the integrator judges the task again
#   after a backoff.
# The first run's block keeps its header, so the integrator reads
# check-tests' failures from the first run (integrate/host.rs `section`).
# candidate_job <job>: one scenario on the candidate (its runs), in the
# background.
candidate_job() {
    if [ -e "$1/listing" ]; then
        listing_run "$1"
        return 0
    fi
    job=$1 job_part=0
    run_name=$(cat "$job/section")
    job_scenario=$(cat "$job/scenario")
    job_say "| == $run_name"
    run_at=$(stage_now)
    run_status=0
    job_run "$job" 1 "$work/candidate" "$job_scenario" || run_status=$?
    [ ! -e "$job/slot-waited" ] || return 0
    job_output 1
    # The task's scenario passes 3 of 3 before it lands (P25): once landed
    # it is every later gate's regression, so a scenario that passes one
    # run in four would cost one gate in four from then on (042, 050 and
    # 054, 2026-11-11). Two more runs on the candidate, each claiming a
    # slot of its own; one that fails rejects the candidate
    # (candidate_printed), and nothing is seeded from it.
    if [ -e "$job/task" ] && [ "$run_status" -eq 0 ]; then
        task_runs=0
        for part in 2 3; do
            job_stage "$(($(stage_now) - run_at))" "exit 0" "$run_name"
            job_say "| == $run_name (run $part of 3: the task's scenario passes 3 of 3 before it lands)"
            run_at=$(stage_now)
            again=0
            job_run "$job" "$part" "$work/candidate" "$job_scenario" || again=$?
            [ ! -e "$job/slot-waited" ] || return 0
            job_output "$part"
            task_runs="$task_runs, then $again"
            if [ "$again" -ne 0 ]; then
                run_status=$again
                printf '%s\n' "$task_runs on the candidate" >"$job/runs"
                : >"$job/unsteady"
                break
            fi
        done
    fi
    if [ "$run_status" -eq 0 ] && [ -s "$job/seed-entry" ] && [ ! -s "$job/never-started" ]; then
        seed
    fi
    is_check=""
    case "$(basename "$job_scenario")" in check-*) is_check=1 ;; esac
    if [ -n "$is_check" ] && [ "$run_status" -ne 0 ]; then
        job_stage "$(($(stage_now) - run_at))" "exit $run_status" "$run_name"
        job_say "| == $run_name (again: a failing check runs twice)"
        run_at=$(stage_now)
        again=0
        job_run "$job" 2 "$work/candidate" "$job_scenario" || again=$?
        [ ! -e "$job/slot-waited" ] || return 0
        job_output 2
        if [ "$again" -eq 0 ]; then
            job_say "| $(basename "$job_scenario") failed once ($run_status) and passed again on the candidate: a flake, not a regression"
            basename "$job_scenario" >"$job/flake"
            run_status=0
        else
            again_ms=$(($(stage_now) - run_at))
            job_stage "$again_ms" "exit $again" "$run_name (again)"
            run_at=$(stage_now)
            base_name="base: $(basename "$job_scenario") (it failed twice on the candidate)"
            # Failed twice, but no test failed in both runs (objective 208
            # (b), rev-f on #28): each failing test passed in the other run,
            # the check's flake rule test by test. Only when both runs exit
            # 1 and both name their failing tests (`FAILED <test>:`, as
            # check-tests.sh prints them, each run naming every failing test:
            # --no-fail-fast); a run that names none (a build that failed, a
            # crash) still goes to the base, and so does one with a test
            # binary that ended without naming its failure (`CRASHED
            # <target>:`, an abort or a kill: it names no test, so the two
            # runs cannot be compared; rev-g's F1 on 208 R1).
            apart=""
            # P1-1: the shared classifier's rc decides the test-by-test flake
            # rule explicitly. rc1 is a valid empty intersection (the two runs
            # name disjoint failing tests -> apart flake); rc0 means shared
            # failures exist (not apart -> the base matrix below); rc>=2 is a
            # classifier/IO failure: this job subshell exits 3 without a result,
            # the watchdog marks the job `error`, and candidate_printed exits 3
            # — never a silent flake that lets the candidate pass.
            apart_preconditions=0
            if [ "$run_status" -eq 1 ] && [ "$again" -eq 1 ] &&
                grep -q '^FAILED ' "$job/out.1" 2>/dev/null && grep -q '^FAILED ' "$job/out.2" 2>/dev/null &&
                ! grep -q '^CRASHED ' "$job/out.1" 2>/dev/null && ! grep -q '^CRASHED ' "$job/out.2" 2>/dev/null; then
                apart_preconditions=1
            fi
            if [ "$apart_preconditions" -eq 1 ]; then
                apart_shared_rc=0
                shared_failed "$job/out.1" "$job/out.2" "$job/shared" ||
                    apart_shared_rc=$?
                if [ "$apart_shared_rc" -eq 1 ]; then
                    apart=1
                elif [ "$apart_shared_rc" -ge 2 ]; then
                    echo "gate: classify-failures shared failed for $(basename "$job_scenario") candidate runs (rc=$apart_shared_rc); failing closed" >&2
                    exit 3
                fi
                # rc0: shared failing tests exist -> not apart; fall through to
                # the like-for-like base matrix.
            fi
            if [ -n "$apart" ]; then
                # The names are only the message's evidence, but the classifier
                # must still be checked: a read/IO failure is a gate error, not
                # an empty name list.
                names1=""
                names2=""
                names1=$(failed_names "$job/out.1") || {
                    echo "gate: classify-failures names failed for $job/out.1 (rc=$?); failing closed" >&2
                    exit 3
                }
                names2=$(failed_names "$job/out.2") || {
                    echo "gate: classify-failures names failed for $job/out.2 (rc=$?); failing closed" >&2
                    exit 3
                }
                job_say "| $(basename "$job_scenario") failed twice on the candidate (1, then 1) but no test failed in both runs ($names1; then $names2): each failing test passed in the other run, a flake, not a regression"
                basename "$job_scenario" >"$job/flake"
                run_status=0
            else
                # Like for like before a rejection (objective 208 (c), rev-f on
                # #28): beside the gate's other jobs, a pass on the base sends
                # the candidate to a run alone on a fresh server (solo_run)
                # before any rejection. The base's run stays beside the other
                # jobs, so a check that fails there too waits for nothing.
                check_alone=""
                if [ "$gate_jobs" -gt 1 ] && ! runs_alone "$job_scenario"; then
                    check_alone=1
                fi
                job_say "| == $base_name"
                if ! base_ready; then
                    job_say "| the base cannot be built to run it: no verdict on the candidate"
                    printf '%s\n' "$run_status, then $again on the candidate; the base does not build" >"$job/runs"
                    run_status=abort
                else
                    on_base=0
                    job_run "$job" 3 "$work/baseline" "$job_scenario" || on_base=$?
                    [ ! -e "$job/slot-waited" ] || return 0
                    job_output 3
                    base_ms=$(($(stage_now) - run_at))
                    job_stage "$base_ms" "exit $on_base" "$base_name"
                    if [ "$on_base" -eq 0 ] && [ -n "$check_alone" ]; then
                        # The decisive run: the candidate alone, on a fresh
                        # server, as the base just ran (solo_run's words and
                        # results, a regression's).
                        on_candidate="$run_status, then $again"
                        base_runs=$on_base base_ms_list=$base_ms base_ms_max=$base_ms
                        : >"$job/alone.asked"
                        until [ -e "$job/alone.now" ]; do sleep 0.2; done
                        solo_base_how="beside the gate's other runs"
                        solo_run "$job" "$(basename "$job_scenario")" || return 0
                    elif [ "$on_base" -eq 0 ]; then
                        job_say "| $(basename "$job_scenario") passes on the base and failed twice on the candidate: a regression"
                        run_status=$again
                    else
                        # Once more on the base: two runs that fail with the same
                        # failing tests say main is red on the check (main_red),
                        # not this candidate's doing and not the host's for one
                        # run; anything else stays the host's or the harness's.
                        job_say "| == $base_name (again: is main red on it?)"
                        run_at=$(stage_now)
                        on_base2=0
                        job_run "$job" 4 "$work/baseline" "$job_scenario" || on_base2=$?
                        [ ! -e "$job/slot-waited" ] || return 0
                        job_output 4
                        job_stage "$(($(stage_now) - run_at))" "exit $on_base2" "$base_name (again)"
                        # scripts/rsi/nightly.sh reads these words exactly (a check
                        # main fails on every run, judged against itself, is its
                        # red): reword them there too.
                        printf '%s\n' "$run_status, then $again on the candidate; $on_base, then $on_base2 on the base" >"$job/runs"
                        base_red_shared_rc=0
                        base_red_preconditions=0
                        if [ "$on_base" -eq 1 ] && [ "$on_base2" -eq 1 ]; then
                            base_red_preconditions=1
                            shared_failed "$job/out.3" "$job/out.4" "$job/main-red" ||
                                base_red_shared_rc=$?
                        fi
                        if [ "$base_red_preconditions" -eq 1 ] && [ "$base_red_shared_rc" -eq 0 ]; then
                            job_say "| $(basename "$job_scenario") fails on the base twice with the same failing tests: main is red on it, no verdict on the candidate"
                            run_status=main_red
                            # An owner's push: unsolved on the base only for the
                            # tests main fails; one more the candidate fails is
                            # its own regression. A candidate test binary that
                            # crashed (CRASHED names no test) is never covered by
                            # that FAILED-test baseline: reject it outright.
                            if [ "${SPAWN_GATE_RED_UNSOLVED-}" = 1 ]; then
                                red_crashed=""
                                red_crashed=$(crashed_lines "$job/out.1" "$job/out.2") || {
                                    echo "gate: classify-failures crashed failed for $(basename "$job_scenario") candidate runs (rc=$?); failing closed" >&2
                                    exit 3
                                }
                                if [ -n "$red_crashed" ]; then
                                    job_say "| $(basename "$job_scenario"): a candidate test binary crashed ($(printf '%s' "$red_crashed" | tr '\n' ' ' | sed 's/ $//')): CRASHED names no failed test and main's red baseline tracks FAILED tests only under SPAWN_GATE_RED_UNSOLVED: a regression"
                                    run_status=$again
                                fi
                                red_new=""
                                red_new=$(new_failures "$job/main-red" "$job/out.1" "$job/out.2") || {
                                    echo "gate: classify-failures new failed for $(basename "$job_scenario") (rc=$?); failing closed" >&2
                                    exit 3
                                }
                                if [ -n "$red_new" ]; then
                                    job_say "| $(basename "$job_scenario"): the candidate fails what main's red runs do not ($(printf '%s' "$red_new" | tr '\n' ' ' | sed 's/ $//')): a regression"
                                    run_status=$again
                                fi
                            fi
                        elif [ "$base_red_preconditions" -eq 1 ] && [ "$base_red_shared_rc" -ge 2 ]; then
                            # Classifier/IO failure on the base-red comparison:
                            # fail closed (job error -> candidate_printed rc3),
                            # never classify as abort-and-continue or main-red.
                            echo "gate: classify-failures shared failed for the base re-runs of $(basename "$job_scenario") (rc=$base_red_shared_rc); failing closed" >&2
                            exit 3
                        else
                            rm -f "$job/main-red"
                            job_say "| $(basename "$job_scenario") fails on the base too ($on_base, then $on_base2): a host or harness fault, no verdict on the candidate"
                            run_status=abort
                        fi
                    fi
                    run_name=$base_name
                fi
            fi
        fi
    fi
    # Three classes of a failing regression (see the header): a numbered
    # scenario the base solved, failing as a regression. Its runs, each
    # with its stage line; what they mean is the printer's to say and to
    # act on (candidate_printed), from the job's result: the candidate's
    # last failing status (a candidate failure), `defect`, `unstable`, or
    # `abort` with <job>/infrastructure.
    if [ -z "$is_check" ] && [ ! -e "$job/task" ] && [ "$run_status" -ne 0 ] && [ "$run_status" -ne 6 ] &&
        [ "$(base_result "$job_scenario")" = solved ]; then
        job_name=$(basename "$job_scenario")
        job_stage "$(($(stage_now) - run_at))" "exit $run_status" "$run_name"
        job_say "| == $run_name (again: a failing regression runs twice)"
        run_at=$(stage_now)
        again=0
        job_run "$job" 2 "$work/candidate" "$job_scenario" || again=$?
        [ ! -e "$job/slot-waited" ] || return 0
        job_output 2
        again_ms=$(($(stage_now) - run_at))
        job_stage "$again_ms" "exit $again" "$run_name (again)"
        on_candidate="$run_status, then $again"
        failed=1 third=0
        [ "$again" -eq 0 ] || failed=2
        # Only an exit 1 is the scenario's verdict that a check failed: a
        # vote against the candidate. An exit 2 (or more) is the harness
        # saying it could not judge, no evidence against the candidate
        # (056 in judging 01a1cc27de: 2, then 0, then 2, rejected as a
        # candidate failure). `votes` counts the 1s.
        votes=0
        [ "$run_status" -ne 1 ] || votes=$((votes + 1))
        [ "$again" -ne 1 ] || votes=$((votes + 1))
        base_name="base: $job_name (it failed on the candidate: does the base pass it now?)"
        # Alone from here to the job's end (run_jobs): the base's run is
        # beside nothing else of this gate, least of all the candidate's
        # other runs, whose load is the candidate's to make.
        : >"$job/alone.asked"
        until [ -e "$job/alone.now" ]; do sleep 0.2; done
        job_say "| == $base_name"
        run_at=$(stage_now)
        # A test server no candidate run used, for the base's runs: a
        # second server of the gate's own, from the gate's copy of the
        # template (gate_pg_start, as the candidate phase's fresh one), in
        # this job's directory. The gate's server was never this
        # subshell's: its pid is forgotten first, so nothing here stops it.
        late_pg=""
        if ! base_ready; then
            printf '%s\n' "$on_candidate on the candidate; the base does not build" >"$job/runs"
            echo "the base cannot be built to run it" >"$job/infrastructure"
            run_status=abort
        elif [ -n "$gate_pg" ] && ! {
            gate_pg_pid=""
            gate_pg_start "$job/pg.base" 1
        }; then
            gate_pg_stop
            printf '%s\n' "$on_candidate on the candidate; no run on the base" >"$job/runs"
            echo "the test server of its own for the base's run did not start" >"$job/infrastructure"
            run_status=abort
        else
            if [ -n "$gate_pg" ]; then
                late_pg=1
                sandbox_db_socket=$gate_pg_socket
                job_say "| test database: a server of their own for the base's runs of $job_name, which no candidate run used, up in $gate_pg_ms ms"
            fi
            # The base, now: a run that exits 1 settles it, a pass is run
            # once more.
            on_base=0
            job_run "$job" 3 "$work/baseline" "$job_scenario" || on_base=$?
            [ ! -e "$job/slot-waited" ] || return 0
            job_output 3
            base_ms=$(($(stage_now) - run_at))
            job_stage "$base_ms" "exit $on_base" "$base_name"
            base_runs=$on_base
            base_ms_list=$base_ms base_ms_max=$base_ms
            if [ "$on_base" -eq 0 ]; then
                job_say "| == $base_name (again)"
                run_at=$(stage_now)
                job_run "$job" 4 "$work/baseline" "$job_scenario" || on_base=$?
                [ ! -e "$job/slot-waited" ] || return 0
                job_output 4
                base_ms=$(($(stage_now) - run_at))
                job_stage "$base_ms" "exit $on_base" "$base_name (again)"
                base_runs="0, then $on_base"
                base_ms_list="$base_ms_list,$base_ms"
                [ "$base_ms" -le "$base_ms_max" ] || base_ms_max=$base_ms
            fi
            if [ -n "$late_pg" ]; then
                gate_pg_stop
                sandbox_db_socket=""
            fi
            if [ "$on_base" -eq 0 ] && [ "$failed" -eq 1 ]; then
                # Failed, then passed, and the base passes: the third run
                # on the candidate says whether it fails more often than
                # not.
                job_say "| == $run_name (a third run: it failed once and passed once)"
                run_at=$(stage_now)
                job_run "$job" 5 "$work/candidate" "$job_scenario" || third=$?
                [ ! -e "$job/slot-waited" ] || return 0
                job_output 5
                job_stage "$(($(stage_now) - run_at))" "exit $third" "$run_name (a third run)"
                on_candidate="$on_candidate, then $third"
                [ "$third" -eq 0 ] || failed=2
                [ "$third" -ne 1 ] || votes=$((votes + 1))
            fi
            printf '%s\n' "$on_candidate on the candidate; $base_runs on the base, run now" >"$job/runs"
            case "$on_base" in
            0)
                # Two exit 1s; or one exit 1 and no pass, the other run the
                # harness's: a candidate can foul its own test server (the
                # second run then exits 2), and no run of it ever passed.
                if [ "$votes" -ge 2 ] && [ "$gate_jobs" -gt 1 ] && ! runs_alone "$job_scenario"; then
                    # Two exit 1s, but run beside the gate's other jobs on
                    # the candidate phase's server, while the base passed
                    # alone on a fresh one: unlike conditions (099 on 322: a
                    # race that fails under load). The decisive run is the
                    # candidate's under the base's conditions: alone (the
                    # job holds alone.now), on a fresh server of its own, in
                    # a fresh sandbox (design-gate-like-for-like.md, R2).
                    solo_run "$job" "$job_name" || return 0
                elif [ "$votes" -ge 2 ] || { [ "$votes" -eq 1 ] && [ "$again" -ne 0 ]; }; then
                    job_say "| $job_name fails on the candidate ($on_candidate) and passes on the base, run now ($base_runs): candidate failure"
                    # The status of its last failing run.
                    [ "$again" -eq 0 ] || run_status=$again
                    [ "${third:-0}" -eq 0 ] || run_status=$third
                elif [ "$votes" -eq 1 ] && [ "$failed" -lt 2 ]; then
                    # One exit 1 among passes.
                    run_status=unstable
                else
                    # A failure that is the harness's (an exit 2 or more)
                    # and fewer than two exit 1s: no verdict on the
                    # candidate, and never accepted on it either.
                    run_status=harness
                fi
                ;;
            1)
                run_status=defect
                # On a shared test server the base's run saw what the
                # candidate's runs left there: no evidence either way.
                if [ -z "$gate_pg" ] && [ -n "$db_socket" ]; then
                    echo "it fails on the base too, run now, but on the test server the candidate's runs used (a shared one: the gate has no server of its own, SPAWN_GATE_PG_BIN or SPAWN_GATE_PG_IMAGE), where the base's failure may be the candidate's doing" >"$job/infrastructure"
                    run_status=abort
                fi
                ;;
            *)
                echo "its run on the base exited $on_base, neither 0 nor 1" >"$job/infrastructure"
                run_status=abort
                ;;
            esac
        fi
        run_name=$base_name
    fi
    # The last run's time; a check that failed twice has a stage line for
    # each of its runs already, so its verdict's line adds none.
    if [ -n "${again_ms-}" ]; then
        echo 0 >"$job/ms"
    else
        echo "$(($(stage_now) - run_at))" >"$job/ms"
    fi
    echo "$run_name" >"$job/last"
    job_done "$run_status"
}
# decisive <job>: 0 when its failure is the verdict: the task scenario's, or
# a regression's (an objective the base did not leave unsolved).
decisive() {
    [ "$(cat "$1/result")" != 0 ] || return 1
    # A scenario the host cannot judge is no verdict either way (below).
    [ "$(cat "$1/result")" != 6 ] || return 1
    # A check main is red on, for an owner's push (SPAWN_GATE_RED_UNSOLVED):
    # unsolved on the base, the rest still judged.
    if [ "$(cat "$1/result")" = main_red ] && [ "${SPAWN_GATE_RED_UNSOLVED-}" = 1 ]; then
        return 1
    fi
    # A validator defect, for the owner's own candidate: the rest is still
    # judged ("Three classes of a failing regression"). For a task's it is
    # the gate's answer, no verdict.
    if [ "$(cat "$1/result")" = defect ] && [ -n "$owner_candidate" ]; then
        return 1
    fi
    [ -e "$1/task" ] || [ "$(cat "$1/result")" = error ] ||
        [ "$(base_result "$(cat "$1/scenario")")" != unsolved ]
}
candidate_finished() {
    if decisive "$1"; then [ "$2" -ge "$jobs_stop" ] || jobs_stop=$2; fi
}
# candidate_printed <job> <n>: its block, then what it means.
candidate_printed() {
    job_print "$1"
    if [ -e "$1/listing" ]; then
        listing_printed "$1"
        return 0
    fi
    # A check that failed once and passed again: named in the verdict.
    if [ -s "$1/flake" ]; then
        printf '%s\n' "$(cat "$1/flake")" >>"$work/list-flakes"
    fi
    # A result reused from the base (add_candidate_job): no run, so no
    # run's stage line and nothing to judge; named in the verdict.
    if [ -e "$1/reused" ]; then
        printf '%s\n' "$(basename "$(cat "$1/scenario")")" >>"$work/list-reused"
        stage_emit gate reused 0 "$(cat "$1/section")"
        return 0
    fi
    printed_name=$(cat "$1/section")
    printed_ms=$(cat "$1/ms" 2>/dev/null || echo 0)
    printed_status=$(cat "$1/result")
    printed_scenario=$(cat "$1/scenario")
    # No room to judge now (a run gave up waiting for a slot): that is the
    # answer whatever else the job's status would have meant — never a
    # rejection, and never the "failed twice" story below, which would be
    # untrue of a run that never started.
    if [ -e "$1/slot-waited" ]; then slot_no_room "$1"; fi
    if [ -s "$1/never-started" ]; then
        sandbox_fault "$1/never-started" "$(basename "$printed_scenario")"
    fi
    if [ "$printed_status" = error ]; then
        phase_time candidate
        echo "gate: the gate could not run $(basename "$printed_scenario") on the candidate" >&2
        exit 3
    fi
    if [ "$printed_status" = 6 ]; then
        # The scenario says the host cannot judge it (see "A scenario that
        # cannot be judged here"): not a rejection, whatever it is. A
        # regression is skipped; the task itself cannot be judged, so the
        # gate answers the fact, not a verdict.
        if [ -e "$1/task" ]; then
            phase_time candidate
            run_stage "cannot_judge|$printed_name" "$printed_ms"
            cannot_judge "$(basename "$printed_scenario")" "$printed_status"
        fi
        echo "| $(basename "$printed_scenario") cannot be judged here: not a regression"
        run_stage "skipped|$printed_name" "$printed_ms"
        return 0
    fi
    if [ "$printed_status" = main_red ] && [ "${SPAWN_GATE_RED_UNSOLVED-}" = 1 ]; then
        echo "| $(basename "$printed_scenario") fails on the base twice with the same failing tests: main is red on it, so it is unsolved on the base (SPAWN_GATE_RED_UNSOLVED): not a regression"
        run_stage "skipped|$printed_name" "$printed_ms"
        return 0
    fi
    if [ "$printed_status" = main_red ]; then
        run_stage "host_fault|$(cat "$1/last")" "$printed_ms"
        phase_time candidate
        echo "| $(basename "$printed_scenario") fails on the base twice with the same failing tests: main is red on it, no verdict"
        main_red "$(basename "$printed_scenario")" "$(cat "$1/runs" 2>/dev/null)" "$1/main-red"
    fi
    if [ "$printed_status" = defect ]; then
        # The validator fails on the base too, run now: no evidence against
        # the candidate. The owner's own candidate is judged on the rest;
        # a task's gets no verdict, since a base run after its code ran may
        # never accept it (the header).
        printed_runs=$(cat "$1/runs" 2>/dev/null)
        printf '%s\n' "$(basename "$printed_scenario")" >>"$work/list-validator-defects"
        known_failure_note "$printed_scenario"
        if [ -n "$owner_candidate" ]; then
            echo "| $(basename "$printed_scenario") fails on the candidate and on the base, run now ($printed_runs): validator defect (fails on the base too, under the same conditions), not a rejection; the owner's candidate is judged on the rest, and the verdict names it"
            run_stage "validator_defect|$printed_name" "$printed_ms"
            return 0
        fi
        run_stage "host_fault|$(cat "$1/last")" "$printed_ms"
        phase_time candidate
        echo "| $(basename "$printed_scenario") fails on the candidate and on the base, run now ($printed_runs): validator defect (fails on the base too, under the same conditions), not a rejection; no verdict on a task's candidate from a base run that came after its code ran"
        host_fault "$(basename "$printed_scenario")" "candidate and base" "$printed_runs" \
            "validator defect: $(basename "$printed_scenario") fails on the base too, run now under the same conditions ($printed_runs): not a verdict on the candidate, and never a rejection" \
            validator_defect
    fi
    if [ "$printed_status" = unstable ]; then
        printed_runs=$(cat "$1/runs" 2>/dev/null)
        known_failure_note "$printed_scenario"
        run_stage "cannot_judge|$(cat "$1/last")" "$printed_ms"
        phase_time candidate
        echo "| $(basename "$printed_scenario") failed one of three runs on the candidate and the base passes it ($printed_runs): unstable on the candidate, neither a pass nor a candidate failure: infrastructure (cannot judge), no verdict"
        # In the words the integrator quotes as the cause (cannot_judge_cause).
        echo "| $(basename "$printed_scenario" .sh): cannot judge: unstable on the candidate ($printed_runs)"
        cannot_judge "$(basename "$printed_scenario")" "$printed_runs" "" \
            "unstable on the candidate: it failed one of three runs there and the base passes it ($printed_runs)"
    fi
    if [ "$printed_status" = load_sensitive ]; then
        # Two exit 1s at load on the candidate, a pass alone there as on
        # the base (solo_run): the load's, or a race the candidate brought
        # in that only load shows; nothing here tells which, so no verdict,
        # never an acceptance ("Like for like before a rejection").
        printed_runs=$(cat "$1/runs" 2>/dev/null)
        # Accumulate the one JSON object per line for the cannot_judge
        # emitter's `load_sensitive` array (order = job completion order).
        cat "$1/load-sensitive" >>"$work/list-load-sensitive.jsonl"
        known_failure_note "$printed_scenario"
        run_stage "cannot_judge|$(cat "$1/last")" "$printed_ms"
        phase_time candidate
        # In the words the integrator quotes as the cause (cannot_judge_cause).
        echo "| $(basename "$printed_scenario" .sh): cannot judge: $(cat "$1/reason")"
        cannot_judge "$(basename "$printed_scenario")" "$printed_runs" "" "$(cat "$1/reason")"
    fi
    if [ "$printed_status" = harness ]; then
        # Its failures on the candidate are the harness's (an exit 2 or
        # more) and fewer than two are an exit 1, the scenario's verdict:
        # no evidence against the candidate, and never accepted on it. Or
        # its run alone (solo_run) exited 2 or more: likewise.
        printed_runs=$(cat "$1/runs" 2>/dev/null)
        if [ -e "$1/solo" ]; then
            known_failure_note "$printed_scenario"
            run_stage "cannot_judge|$(cat "$1/last")" "$printed_ms"
            phase_time candidate
            echo "| $(basename "$printed_scenario") failed twice on the candidate at load, and its run alone there exited with the harness's own exit (2 or more), and the base passes it ($printed_runs): harness on the candidate (solo), neither a pass nor a candidate failure: infrastructure (cannot judge), no verdict"
            echo "| $(basename "$printed_scenario" .sh): cannot judge: harness on the candidate (solo) ($printed_runs)"
            cannot_judge "$(basename "$printed_scenario")" "$printed_runs" "" \
                "harness on the candidate (solo): it failed twice at load, its run alone exited with the harness's own exit, and the base passes it ($printed_runs)"
        fi
        known_failure_note "$printed_scenario"
        run_stage "cannot_judge|$(cat "$1/last")" "$printed_ms"
        phase_time candidate
        echo "| $(basename "$printed_scenario") failed on the candidate with the harness's own exit (2 or more) and fewer than two failed checks (exit 1), and the base passes it ($printed_runs): harness on the candidate, neither a pass nor a candidate failure: infrastructure (cannot judge), no verdict"
        # In the words the integrator quotes as the cause (cannot_judge_cause).
        echo "| $(basename "$printed_scenario" .sh): cannot judge: harness on the candidate ($printed_runs)"
        cannot_judge "$(basename "$printed_scenario")" "$printed_runs" "" \
            "harness on the candidate: its failures there are the harness's own exits, fewer than two failed checks, and the base passes it ($printed_runs)"
    fi
    if [ "$printed_status" = abort ] && [ -s "$1/infrastructure" ]; then
        printed_runs=$(cat "$1/runs" 2>/dev/null)
        run_stage "host_fault|$(cat "$1/last")" "$printed_ms"
        phase_time candidate
        echo "| $(basename "$printed_scenario") failed on the candidate and $(cat "$1/infrastructure") ($printed_runs): infrastructure (cannot judge), no verdict"
        host_fault "$(basename "$printed_scenario")" "candidate and base" "$printed_runs" \
            "$(basename "$printed_scenario") failed on the candidate and $(cat "$1/infrastructure") ($printed_runs): a host or harness fault, not a verdict on the candidate"
    fi
    if [ "$printed_status" = abort ]; then
        run_stage "host_fault|$(cat "$1/last")" "$printed_ms"
        phase_time candidate
        echo "| $(basename "$printed_scenario") fails on the candidate and on the base: a host or harness fault, no verdict"
        host_fault "$(basename "$printed_scenario")" "candidate and base" "$(cat "$1/runs" 2>/dev/null)" \
            "$(basename "$printed_scenario") failed twice on the candidate and on the base: a host or harness fault, not a verdict on the candidate"
    fi
    if [ -e "$1/task" ]; then
        # The metric is the scenario's: one line on its stdout. Stderr is
        # never read, and two lines mean candidate code printed one too, so
        # neither counts.
        metrics=$(grep -E '^METRIC [A-Za-z0-9_]+( [a-z]+=[0-9.]+)*$' "$1/out.1" 2>/dev/null || true)
        case "$(printf '%s' "$metrics" | grep -c . || true)" in
        0) ;;
        1) metric=$metrics ;;
        *) echo "| two or more METRIC lines on the scenario's stdout: no metric" ;;
        esac
        if [ "$printed_status" -ne 0 ] && [ -e "$1/unsteady" ]; then
            printed_runs=$(cat "$1/runs" 2>/dev/null)
            run_stage "rejected|$printed_name" "$printed_ms"
            phase_time candidate
            echo "| $(basename "$printed_scenario") passed, then failed on the candidate ($printed_runs): the task's scenario passes 3 of 3 before it lands"
            verdict rejected "scenario is unstable on the candidate ($printed_runs): it must pass 3 of 3 runs before it lands"
            exit 0
        fi
        if [ "$printed_status" -ne 0 ]; then
            run_stage "rejected|$printed_name" "$printed_ms"
            phase_time candidate
            verdict rejected "scenario fails on the candidate"
            exit 0
        fi
    elif [ "$printed_status" -ne 0 ]; then
        # An objective scenario is a regression only if the base solved it,
        # as judged before any candidate code ran.
        if [ "$(base_result "$printed_scenario")" = unsolved ]; then
            if grep -qxF -- "$(basename "$printed_scenario")" "$work/list-red-scenarios"; then
                echo "| $(basename "$printed_scenario") fails on the base too: main is red on it (above), not a verdict on the candidate"
            else
                echo "| $(basename "$printed_scenario") fails on the base too: an unsolved objective, not a regression"
            fi
            run_stage "unsolved|$printed_name" "$printed_ms"
            return 0
        fi
        run_stage "rejected|$printed_name" "$printed_ms"
        phase_time candidate
        known_failure_note "$printed_scenario"
        # Slower alone than the base (solo_run): the reason says so.
        rejected_why="regression: $(basename "$printed_scenario") fails on the candidate"
        [ ! -s "$1/slower" ] || rejected_why="$rejected_why: $(cat "$1/slower")"
        verdict rejected "$rejected_why"
        exit 0
    fi
    # A known failure that passes is known no longer.
    if [ -e "$1/first" ] && [ -n "$known_failure_file" ]; then
        rm -f -- "$known_failure_file" 2>/dev/null || :
    fi
    # A regression run here that passed: named in the verdict ("The
    # regressions that passed"). The task's scenario is the verdict itself.
    if [ ! -e "$1/task" ]; then
        printf '%s\n' "$(basename "$printed_scenario")" >>"$work/list-passed"
    fi
    for out_file in "$1"/out.[0-9]*; do
        [ -f "$out_file" ] || continue
        awk '/^VERIFIED_TESTS / { for (i = 2; i <= NF; i++) if ($i ~ /^[A-Za-z0-9_:-]+$/) print $i }' "$out_file" >>"$work/list-verified-tests"
    done
    run_stage "ok|$printed_name" "$printed_ms"
}
# Seeds from the accepting gate (design-gate-time.md §2). The commit a gate
# accepts is the commit the integrator lands: the next gate's base is this
# gate's candidate, the same commit. So a candidate run of an objective
# scenario that completes with exit 0 is that commit's `solved`, and the
# gate writes it into the base cache under the key a base run of the
# candidate commit would use (objective_key, with the candidate's own
# toolchain probe). A key no later gate computes is never read. A seed is
# taken only where a candidate run sees what a base run sees:
# - a fresh server: the candidate phase gets one of its own, started after
#   the base phase ("A fresh server for the candidate's runs", below), as
#   the next gate's base phase does. A gate with no test database at all
#   seeds too; a gate on the shared test server never does;
# - an objective `<digits>.sh` or the task scenario, never a check, a
#   ratchet, or a scenario that reads SPAWN_BASELINE_TREE (a candidate run
#   sees the old base there, a base run itself) or runs cargo or anything
#   under target/ (the candidate tree's target/debug is the test listing's
#   build, linked again by check-tests while the candidate's runs go on; a
#   base run's is the build hook's), in it or in any file it names
#   (depends_on; for cargo and target/, its whole text). Scenarios run SPAWN_BIN, the build hook's
#   binary in both phases;
# - neighbours: the candidate phase runs the checks (check-tests among
#   them) beside the objectives, the base phase objectives only. The
#   load-sensitive scenarios run alone in both (`serial`); more load beside
#   a run makes it pass no more easily, the same flake risk a base run has;
# - the first run, completed, exit 0 (never a failure, a run stopped or cut
#   short, a sandbox that never started, a run that waited out its slot):
#   only `solved` is ever seeded, never `unsolved` or `cannot_judge`;
# - an entry that holds no result yet, under the key's lock without waiting.
# The entry says where it came from (`seeded-by-gate <candidate> at <UTC
# time>`, entry_result), and the gate that reads it says so.
seeding=""
seed_toolchain_key=""
if [ -z "$base_only" ]; then
    if [ -n "$gate_pg" ] || { [ -z "$db_socket" ] && [ -z "$sandbox_db_url" ]; }; then
        seeding=1
    else
        echo "| base cache: no seeds from this gate's candidate runs: they share the test server, not a fresh one"
    fi
fi
candidate_count=0
add_candidate_job() { # <scenario> <section> [regression]
    candidate_count=$((candidate_count + 1))
    job=$jobs_dir/candidate.$candidate_count
    mkdir "$job"
    printf '%s\n' "$1" >"$job/scenario"
    printf '%s\n' "$2" >"$job/section"
    if runs_alone "$1"; then : >"$job/alone"; fi
    # A regression whose result is the base's ("Results reused from the
    # base"): its job is done before the phase starts, as a base result
    # read from the cache is (run_jobs starts no job that has a result), and
    # its block says what was reused and why. It seeds nothing: only a run
    # writes a cache entry.
    if [ "${3-}" = regression ]; then
        reuse_plan "$1"
        if [ -n "$reuse_why" ]; then
            printf '%s\n' "$reuse_why" >"$job/reused"
            echo "| == $2: not run, the base's result (solved) is reused: $reuse_why" >"$job/text.0"
            printf 'text %s\n' "$job/text.0" >"$job/events"
            echo 0 >"$job/result"
            reused_names="$reused_names $(basename "$1")"
            return 0
        fi
        [ -z "$reuse_not" ] || echo "| $(basename "$1") declares what it reads and is run all the same: $reuse_not"
    fi
    seed_plan "$1"
}
# add_listing_job: the base's listing as the candidate phase's job (first
# in the scenario order; "The base's listing as a job beside the runs").
add_listing_job() {
    candidate_count=$((candidate_count + 1))
    job=$jobs_dir/candidate.$candidate_count
    mkdir "$job"
    echo base-test-listing >"$job/scenario"
    echo "tests: the base's listing, beside the candidate's runs" >"$job/section"
    : >"$job/listing"
    : >"$job/head"
}
# listing_run <job>: in the job's subshell: a host scenario slot, then the
# base listed and cached (base_listing_make, its lines in the block, its
# sandbox a child of this subshell: job_stop ends it). Result 0 listed, 1
# the base's tests do not build; `abort` with slot-waited when it gave up
# waiting for a slot (slot_claim).
listing_run() {
    job=$1 job_part=0
    job_say "| == $(cat "$job/section")"
    run_at=$(stage_now)
    tests_log=$job/tests.log
    slot_claim "$job" || return 0
    listing_status=0
    base_listing_make >>"$job/text.$job_part" 2>&1 || listing_status=1
    # The base listing's own target tree ($work/base-target, several GiB of
    # compiled test artifacts) is never needed after base_listing_make: the
    # runnable names/count are in $work and the ENOSPC evidence is in
    # $job/tests.log. Reclaim it now, before the small $job/ms and
    # $job/result writes, so a 100%-full tmpfs cannot lose the job result.
    rm -rf "$work/base-target" 2>/dev/null || :
    slot_release
    echo "$(($(stage_now) - run_at))" >"$job/ms" 2>/dev/null || :
    job_done "$listing_status"
}
# listing_printed <job>: what the listing means, in the scenario order: no
# room, a sandbox that never started, the base's tests that do not build,
# or the counts and names judged (tests_judge).
listing_printed() {
    [ ! -e "$1/slot-waited" ] || slot_no_room "$1"
    if [ -s "$work/sandbox-never-started" ]; then sandbox_fault "$work/sandbox-never-started"; fi
    if [ "$(cat "$1/result")" != 0 ]; then
        bar '| tests: ' "$1/tests.log" 2>/dev/null | tail -n 30
        phase_time candidate
        # The live N252 misclassification: the cold-base listing's cargo
        # hit ENOSPC on the full tmpfs slot (rustc IO failure / ld bus
        # error) and this site blamed the base with a false "base tests do
        # not build" rejection. The base is trusted owner-landed main, so
        # its toolchain log signature suffices for the no-room fact.
        no_room_enospc trusted "$work" "$1/tests.log" || verdict rejected "base tests do not build"
        exit 0
    fi
    base_tests=$(cat "$work/tests.base-count")
    run_stage "ok|$(cat "$1/section")" "$(cat "$1/ms" 2>/dev/null || echo 0)"
    echo "| tests cargo runs: $base_tests on the base, $candidate_tests on the candidate"
    tests_judge
}
# same_in_commits <path>: 0 when the base and the candidate commits hold the
# same object at <path> of the tree, or neither holds one.
same_in_commits() {
    [ "$(git --git-dir="$repo" rev-parse --verify --quiet "$base_commit:$1" 2>/dev/null || echo none)" = \
        "$(git --git-dir="$repo" rev-parse --verify --quiet "$candidate_commit:$1" 2>/dev/null || echo none)" ]
}
# reuse_plan <scenario>: whether this regression's result is the base's
# ("Results reused from the base"). Sets reuse_why, the reason as the log
# says it, when it is; else reuse_not, why a scenario that declares what it
# reads is run all the same (nothing for one that declares nothing: it is
# simply run). Every doubt is a run.
reused_names=""
quarantined_names=""
reuse_plan() {
    reuse_why="" reuse_not=""
    reuse_reads=$(declared reads "$1")
    [ -n "$reuse_reads" ] || return 0
    if [ "$gate_reuse" = 0 ]; then
        reuse_not="SPAWN_GATE_REUSE=0"
        return 0
    fi
    # An objective of the scenarios directory: nothing else has a result
    # on the base.
    reuse_name=$(basename "$1")
    case "$reuse_name" in
    *[!0-9].sh | .sh)
        reuse_not="only an objective (<digits>.sh) has a result on the base"
        return 0
        ;;
    esac
    if [ "$(dirname "$1")" != "$scenarios" ] || [ "$1" = "$scenario" ]; then
        reuse_not="it is not a regression of the scenarios directory"
        return 0
    fi
    if runs_alone "$1"; then
        reuse_not="it is on the serial list (load-sensitive: a result there is that run's own)"
        return 0
    fi
    reuse_base=$(base_result "$1")
    if [ "$reuse_base" != solved ]; then
        reuse_not="the base did not solve it ($reuse_base)"
        return 0
    fi
    reuse_held=$(awk -F'|' -v want="$1" '$3 == want { print $1 "|" $2; exit }' "$work/base-binaries")
    if [ -z "$reuse_held" ]; then
        reuse_not="the base's result names no binary it was taken on"
        return 0
    fi
    if [ -z "$candidate_binary" ]; then
        reuse_not="the candidate's build made no target/gate/spawn"
        return 0
    fi
    if [ "${reuse_held%%|*}" != "$candidate_binary" ]; then
        reuse_not="the candidate's spawn (sha256 $(printf '%s' "$candidate_binary" | cut -c1-12)) is not the one the base's result was taken on ($(printf '%s' "${reuse_held%%|*}" | cut -c1-12))"
        return 0
    fi
    # What it declares: `binary`, and paths inside the tree, which must be
    # the same in both commits and in both trees as they are now. A word
    # that is neither is not guessed at.
    for reuse_read in $reuse_reads; do
        [ "$reuse_read" != binary ] || continue
        case "$reuse_read" in
        *[!A-Za-z0-9_./+@-]* | /* | -* | . | ./* | */. | */./* | *..* | target | target/* | */)
            reuse_not="its \`# reads: $reuse_read\` is neither \`binary\` nor a path inside the tree (target/ is no such path)"
            return 0
            ;;
        esac
        if ! same_in_commits "$reuse_read"; then
            reuse_not="$reuse_read, which it reads, differs between the base and the candidate"
            return 0
        fi
        if { [ -e "$work/baseline/$reuse_read" ] || [ -L "$work/baseline/$reuse_read" ] ||
            [ -e "$work/candidate/$reuse_read" ] || [ -L "$work/candidate/$reuse_read" ]; } &&
            ! diff -rq --no-dereference -- "$work/baseline/$reuse_read" "$work/candidate/$reuse_read" >/dev/null 2>&1; then
            reuse_not="$reuse_read, which it reads, differs between the base's tree and the candidate's as they are now"
            return 0
        fi
    done
    # The tree's own copy of the scenario (the controller's place in the
    # tree): a candidate that changes it is run on it.
    reuse_copy=${scenarios#"$controller"/}/$reuse_name
    if ! same_in_commits "$reuse_copy"; then
        reuse_not="the candidate changes $reuse_copy"
        return 0
    fi
    # What no declaration can make reusable, read off the text of the
    # scenario and every file it names, as a seed's is (seed_plan): on the
    # candidate SPAWN_BASELINE_TREE is another tree than the one under test,
    # and cargo and target/ are another build than `spawn`. Here the
    # build's directory is refused by its other names too, which the seed's
    # words miss (`cargo` is not CARGO, and neither holds `target/`):
    # CARGO_TARGET_DIR, which every run is given, and the directory of
    # SPAWN_BIN. A false `# reads: binary` on a scenario that runs another
    # binary of the tree would get past the belt by either (rev-f N2).
    depends_on "$1" >/dev/null
    while IFS= read -r reuse_file; do
        [ -f "$reuse_file" ] || continue
        if grep -q 'SPAWN_BASELINE_TREE' -- "$reuse_file"; then
            reuse_not="${reuse_file#"$scenarios"/} reads SPAWN_BASELINE_TREE"
            return 0
        fi
        if grep -qE '(^|[^A-Za-z0-9_])cargo([^A-Za-z0-9_-]|$)|target/' -- "$reuse_file"; then
            reuse_not="${reuse_file#"$scenarios"/} runs cargo or reads target/"
            return 0
        fi
        if grep -qE 'CARGO_TARGET_DIR|dirname[^|;&]*SPAWN_BIN' -- "$reuse_file"; then
            reuse_not="${reuse_file#"$scenarios"/} names the build's directory (CARGO_TARGET_DIR, or SPAWN_BIN's)"
            return 0
        fi
    done <"$work/deps.files"
    reuse_why="it declares that a run reads only this of the tree: $(printf '%s' "$reuse_reads" | tr '\n' ' '); the candidate's spawn is the binary the base's result was taken on, byte for byte (sha256 $(printf '%s' "$candidate_binary" | cut -c1-12)); the base's result is ${reuse_held#*|}; the scenario and the paths it reads are the same in both trees"
}
# seed_plan <scenario>: $job/seed-entry, the entry a passing first run of
# the scenario seeds, when it may (above).
seed_plan() {
    [ -n "$seeding" ] || return 0
    if [ "$1" != "$scenario" ]; then
        case "$(basename "$1")" in *[!0-9].sh | .sh) return 0 ;; esac
    fi
    grep -q '^# rsi: ratchet' "$1" && return 0
    if [ -z "$seed_toolchain_key" ]; then
        seed_toolchain_key=$(toolchain_probe "$work/candidate" "$work/toolchain.candidate")
    fi
    seed_key=$(objective_key "$candidate_commit" "$seed_toolchain_key" "$1")
    # depends_on (in objective_key) left the scenario and every file it names.
    while IFS= read -r seed_file; do
        [ -f "$seed_file" ] || continue
        if grep -q 'SPAWN_BASELINE_TREE' -- "$seed_file"; then
            echo "| base cache: $(basename "$1") is not seeded: ${seed_file#"$scenarios"/} reads SPAWN_BASELINE_TREE"
            return 0
        fi
        # The whole text, comments too: a word read wrongly can only cost a
        # seed, never make a wrong one.
        if grep -qE '(^|[^A-Za-z0-9_])cargo([^A-Za-z0-9_-]|$)|target/' -- "$seed_file"; then
            echo "| base cache: $(basename "$1") is not seeded: ${seed_file#"$scenarios"/} runs cargo or reads target/"
            return 0
        fi
    done <"$work/deps.files"
    printf '%s\n' "$base_cache/$seed_key" >"$job/seed-entry"
}
# seed <job>: its first run passed; the entry it may seed gets `solved`.
seed() {
    seed_entry=$(cat "$job/seed-entry")
    [ -z "$(entry_result "$seed_entry")" ] || return 0
    command -v flock >/dev/null 2>&1 || return 0
    { command exec 8>>"$seed_entry.lock"; } 2>/dev/null || return 0
    # The binary the run ran, named as a base run names it ("The base
    # cache"): the candidate's `spawn` as its build left it, when it is that
    # still after the run.
    seed_bin=""
    if [ -n "$candidate_binary" ] && [ "$(binary_hash "$work/candidate")" = "$candidate_binary" ]; then
        seed_bin="binary $candidate_binary"
    fi
    if flock -n 8 && [ -z "$(entry_result "$seed_entry")" ] &&
        printf 'solved\nseeded-by-gate %s at %s\n%s' "$candidate_commit" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
            "${seed_bin:+$seed_bin
}" >"$seed_entry.seed.$$" 2>/dev/null &&
        mv -f "$seed_entry.seed.$$" "$seed_entry" 2>/dev/null; then
        job_say "| $(basename "$job_scenario"): solved on the candidate, seeded into the base cache for $(printf '%s' "$candidate_commit" | cut -c1-12) as a base"
    fi
    rm -f "$seed_entry.seed.$$" 2>/dev/null || :
    exec 8>&-
}
# The base's listing when it missed the cache: the first job in the
# scenario order, judged before every run as it was listed before them
# ("The base's listing as a job beside the runs").
[ -z "${tests_pending-}" ] || add_listing_job
# A known failure first (see the header): the first job, before the task's
# own. Not when it is the task's scenario (judged by its own rules, and at
# the head already), nor when no gate runs it as a regression any more.
known_first=""
if [ -n "$known_failure" ] && [ "$scenarios/$known_failure" != "$scenario" ] &&
    ! not_a_regression "$scenarios/$known_failure" && ! is_quarantined "$scenarios/$known_failure"; then
    known_first=$scenarios/$known_failure
    echo "| known failure first: $known_failure ended the last gate of these scenarios that it failed in ($known_failure_file): judged first"
    add_candidate_job "$known_first" "regression: $known_failure must still pass" regression
    : >"$job/first"
    : >"$job/alone"
    [ "$known_failure" != check-tests.sh ] || tests_queued=1
fi
if [ -n "$scenario" ]; then
    add_candidate_job "$scenario" "candidate: $(basename "$scenario") must pass"
    : >"$job/task"
    : >"$job/head"
fi
for other in "$scenarios"/check-tests.sh "$scenarios"/*.sh; do
    [ -f "$other" ] || continue
    [ "$other" = "$scenario" ] && continue
    [ "$other" = "$known_first" ] && continue
    [ "$other" = "$scenarios/check-tests.sh" ] && [ -n "${tests_queued-}" ] && continue
    [ "$other" = "$scenarios/check-tests.sh" ] && tests_queued=1
    not_a_regression "$other" && continue
    if is_quarantined "$other"; then
        printf '%s\n' "$(basename "$other")" >>"$work/list-quarantined"
        quarantined_names="$quarantined_names $(basename "$other")"
        continue
    fi
    add_candidate_job "$other" "regression: $(basename "$other") must still pass" regression
    [ "$other" != "$scenarios/check-tests.sh" ] || : >"$job/head"
done
[ -z "$quarantined_names" ] ||
    echo "| quarantined by the owner's list ($scenarios/quarantined), not run as a regression and named in the verdict:$quarantined_names"
[ -z "$reused_names" ] ||
    echo "| reused from the base, not run on the candidate:$reused_names (SPAWN_GATE_REUSE=0 runs them)"
stage_close ok
# A fresh server for the candidate's runs: the base phase's runs leave the
# server as they leave it, and a candidate run is to see what the next
# gate's base run of this commit will see, a server only this tree's runs
# have used (the seeds above). The same programs, the same password (the
# data of the gate's own copy of the template, gate-pg.sh), the same socket
# path the sandbox is given.
if [ -n "$gate_pg" ] && [ "$candidate_count" -gt 0 ]; then
    gate_pg_stop
    start_server "$work/pg.candidate" candidate
    rm -f "$db_socket"
    if ! ln -P "$gate_pg_socket" "$db_socket" || [ ! -S "$db_socket" ]; then
        echo "gate: cannot link the candidate's fresh test server's socket into $work/test-db" >&2
        exit 3
    fi
    echo "| test database: a fresh server for the candidate's runs, up in $gate_pg_ms ms"
fi
phase_start candidate
run_jobs candidate "$candidate_count" candidate_job candidate_finished candidate_printed
phase_time candidate
verdict accepted
