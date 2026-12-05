# Storage: one place, by kind of object

The goal: everything Spawn knows lives in one store that any machine with the
right credentials can reach, and work in it branches and merges (a branch per
agent, a checkpoint per tool call, fork from any commit, merge back
automatically), durably: a crash or a power loss loses no committed state,
and a rejected branch can be deleted.

Git is not the store either. It versions text; it stores every version of a
file whole. Measured on this host (git 2.56, btrfs):

| Case | Cost per checkpoint |
| --- | --- |
| This repository's tree (5.8k files, ignored build output), index rebuilt for every checkpoint | 7–25 ms |
| Same, index kept between checkpoints (historical Git workspace baseline) | 2–3 ms |
| A 200 MiB binary committed to git, with 1 MiB rewritten between checkpoints | **3.1 s** on the Bridge's loop, **+211 MiB** in the repository each time; repacking three versions still takes 622 MiB |

So each kind of object goes where its shape fits, and a workspace file
over a size cap stays out of workspace checkpoints (below). The repeatable end-to-end benchmark
for these host storage paths is in [storage-benchmark.md](storage-benchmark.md).

## Kinds of object

| Kind | Examples | Shape | Branch / merge | Store | Built |
| --- | --- | --- | --- | --- | --- |
| Facts | events, commands, missions, tasks, gate verdicts, landings | small rows, append-only | no branches: one truth, folded | PostgreSQL (`spawn_events` and folds) | yes |
| Source text | code, docs, configs, scenarios, backlog | small text files | branch per agent; three-way merge with the source's `.gitattributes` rules (read from `main`) | git: the mission's source repository | yes |
| Workspace snapshots | the whole tree an agent works in, at every tool call | many files, few change per checkpoint | immutable D6 Merkle snapshot tracked by CAS ref; fork is O(1) | `.d6/cas` + PostgreSQL `spawn_refs` (`RefLedger`); exported at the Git border via `GitBorderAdapter` | yes |
| Large and binary files | weights, datasets, images, archives | MB–GB, opaque | content-addressed chunked CAS; binary merge across borders | D6 CAS chunks in `.d6/cas` (workspace capture capped at `SPAWN_MAX_FILE_MB`, default 100 MiB); Git border export streams raw blobs up to the fixed 100 MiB `spawn_cas::GIT_POINTER_THRESHOLD` (`<= 100 MiB`) and `spawn-pointer-v1` pointers strictly above it (`> 100 MiB`), regardless of `SPAWN_MAX_FILE_MB` | yes |
| Streams | transcripts, engine output, gate logs | append-only, read in order | none | the transcript archive beside the workspaces (below); gate logs in `task.gated` records | yes, host-local |
| Derived caches | `target/`, `node_modules/`, the kache store, verified standalone gate binaries | rebuildable, large, hot | none; never authoritative | local to each host (kache may share a remote) | yes |
| Secrets | `spawn.env`, test URLs, keys | tiny | none | never stored centrally | yes |

The standalone gate cache lives at `${SPAWN_GATE_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/spawn-gate}/<version>/`. Each asset is a derived, executable copy of the exact `thinkseek/spawn-gate` release named by `deploy/gate/pin-manifest.json`, not release provenance by itself: `gate-fetch.sh` reuses one offline only after checking its regular non-symlink type, exact byte size and SHA-256. New downloads are verified in a private temporary sibling directory and atomically renamed into the versioned cache as mode `0755`.

## Branching and merging

A workspace snapshot is an immutable content-addressed D6 Merkle snapshot
stored in `.d6/cas` and tracked in PostgreSQL `RefLedger` (`spawn_refs`,
see [d6-cas-v1.md](d6-cas-v1.md)): its tree holds every workspace file up
to the size cap ("Files over the cap", below), except build output,
`.spawn/` and the engine's own runtime files ("The engine's runtime
files", below). The snapshot digest alone represents the whole workspace;
`.sources/` mirrors, gate bundles, and `main` landings cross the external
Git border through `GitBorderAdapter`.

Every git Spawn runs, the store's and the controller's, runs in the C
locale (`LC_ALL=C`, no `LANGUAGE`; `spawn_host::git_command`). Spawn reads
what git answers (a push's summary, a merge's conflict kinds, listings, the
error it quotes in a record or a note), and a host whose locale is
translated (`LANG=zh_CN.UTF-8`) would otherwise get git's messages in its
language. The Herdr terminal host (`herdr-core` / `spawn-hc`, or `herdr`) is
given no forced `LC_ALL=C` override: its RPC protocol is JSON rather than
translated prose, and forcing a locale on the server would reach every
terminal pane.

Workspace checkpoints are pure-Rust D6 CAS snapshots (no `git` subprocess);
external Git border exports (`GitBorderAdapter` and landings) never sign,
whatever the host's git configuration says (`commit-tree` ignores
`commit.gpgSign`, and a landing passes `--no-gpg-sign`; a test forces signing
and makes both). A test's own git (a seed's `init`, `add` and `commit`) runs
through `spawn_host::test_git_command` (feature `testing`), without the user's
or the system's git configuration, so a host whose `~/.gitconfig` signs every
commit with a key no agent holds cannot hang or fail a test.

- **Checkpoint** (every tool call, turn end, exit): `D6Workspace` scans the
  working tree against the previous D6 Merkle snapshot (reusing unchanged blob
  and tree digests via stat metadata) and advances the branch ref
  transactionally in `RefLedger`. Cost is proportional to what changed. The same
  Merkle snapshot is recorded for the workspace a set-aside keeps and for a
  stale workspace's snapshot.
- **A turn's checkpoint is part of the turn's end.** When the Bridge reads a
  turn's end from the transcript, it checkpoints the workspace and records the
  `artifact.committed` first, then the `turn.stopped` (or `turn.failed`),
  in the same tick. A checkpoint that fails holds the line back: the end is
  recorded only once the snapshot works. A turn that changed nothing has no
  new snapshot and no `artifact.committed`: its checkpoint is the branch head
  as it stands (the agent's latest `artifact.committed`). So whoever reads a
  turn's end from the log, wherever it runs, also finds the checkpoint of
  what the turn wrote.
- **Branch**: tracked in PostgreSQL `RefLedger` (`spawn_refs` plus append-only
  `refs.journal`) per `(project, branch)`, advanced by compare-and-swap
  (`spawn_ref_cas`) on the expected snapshot digest (no per-branch git
  `<index>.lock` files), and exported at the external Git border as
  `spawn/<agent>`.
- **Files the agent wrote** are opened by the controller one way only
  (`spawn_host::agent_files`): parents walked through held descriptors
  without following a symlink, the file `O_NOFOLLOW | O_NONBLOCK`, its stat
  from the descriptor, anything but a regular file refused, reads bounded.
  The pending-merge marker check and the task report and delivery marks
  (`.spawn/report.md`, `.spawn/deliveries/`) read and write that way.
- **Fork from any commit**: a new branch at an existing snapshot. No data is
  copied; sub-agents fork recursively.
  `start {from}` names another agent of the same mission source (its branch
  head) or a full commit/snapshot id in the store; anything else fails the
  start. An agent whose branch exists keeps it (the tick report warns that
  `from` was ignored). The start that creates a branch records where it began
  on `execution.started` (`fork: {from, commit}`; `from` is `main` or the
  start's `from`; only records from before the cross-host cut say
  `spawn/<agent>`).
- **One host**: a branch lives in this host's D6 store (`.d6/cas` +
  `RefLedger`, exported at the border through this host's `.sources/` mirror),
  and a start takes nothing from the source but `main` (the owner's decision:
  Spawn runs on one host).
- **Published for landing**: every branch that moved (a checkpoint commit, a
  merge, a new branch) is pushed to the mission's source as `spawn/<agent>`
  without force (a rewritten branch is refused and warned, not overwritten),
  from a background pusher off the Bridge's loop: at most one push per
  branch every 5 s, carrying the head as it is then, failures retried with
  backoff, and what still waits pushed when the store drops (a one-shot
  `spawn tick`, or `spawn loop` ending on SIGTERM after its pass). A process
  has one pusher per source, for its whole life, and every store it builds
  pushes through it: the Bridge's, and the one-shot stores the dispatcher
  and the integrator build for a merge of main or a set-aside. So a source
  has one queue and one pusher thread per process, however many merges it
  sees. What a one-shot store changed is pushed at once, on the caller's
  thread, never beside a push of the same branch; a push that fails there
  stays queued and the pusher's thread retries it. The queue is in memory,
  so a new Bridge queues again the branch of every agent with an open task,
  and the integrator, when the pushed branch lacks the agent's latest
  recorded checkpoint and this host's branch head is that checkpoint,
  pushes it again before it judges the task `stale`: a push lost with a
  killed process is made after the restart (a branch the source already
  has is a no-op push). Only a source that is a directory on this host receives
  branches: a remote may be public, and every agent commit would leave the
  host.
- **Main at a start or resume**: the Bridge merges main into an agent's
  branch only when an execution starts or resumes, before its workspace is
  mounted, and never while a turn runs: nothing changes files under a
  working agent (two merges between turns, below, are not the Bridge's).
  When the source's `main` moved (the mirror's `main` is fetched at most
  every 30 s and imported into D6 for this), it is merged into the branch if,
  and only if, the merge is clean (`spawn_host::merkle_merge::merge_snapshots`,
  reading `.gitattributes` rules from `main`, which only the gate moves; the
  integrator lands at the Git border with the same `main` rules via
  `git merge-tree --attr-source=main`). The branch then moves by
  compare-and-swap in `RefLedger` to a merge snapshot (parents: the head,
  `main`), recorded as `artifact.committed` with reason `base_merged` and the
  files it changed, and the mount materializes it. Any
  conflict leaves the branch as it is: the execution starts on it, and the
  conflict is recorded as `merge.conflicted {files, marked: false}` (keyed by
  the branch head and the files, so a retried start records it once) for the
  supervisor and the integrator. `notice.typed` and `notice.received`
  records, written while main was merged after every turn, still decode and
  change nothing.
- **Main into a workspace**: a worker that never restarts (a resident) would
  never get main that way, and every piece of its work after main moved
  would be judged `conflict` with nothing to resolve. So main is also merged
  into the agent's mounted workspace (`merge_base`, routed and refreshed by
  `MissionWorkspaces`, holding the branch's lock so no checkpoint reads the
  directory halfway) at two moments when the agent is idle between turns
  (spawn-cli's `main_merge`). Both moments are chosen on facts read
  earlier, so the store asks again, under the branch's lock, after the
  fetch of main and right before it writes anything (`merge_base_when`), on
  the dispatcher's facts read then: no command in flight in the session, no
  stop under way, and a live worker stopped at its prompt, judged on its
  latest fact (the rule a revision is typed in by). The Bridge types into
  an engine under the same lock (`WorkspaceStore::hold`), so a turn typed in
  meanwhile is seen. A worker that is not idle keeps its workspace as it is
  and the merge waits: the integrator's `conflict` note says main is merged
  when the revision is typed in (the dispatcher's merge below), and a
  delivery whose merge finds the worker busy is not sent that pass and is
  tried again on the next:
  - the integrator's `conflict` verdict, before the verdict is recorded, so
    its note names the files that now carry markers;
  - the dispatcher's delivery of a task typed into a live worker, so the
    task starts from main and its text says what the merge did. (A start or
    resume mounts later; the Bridge's clean merge above covers it.) The
    text names the files of every `base_merged` record since the last
    delivery the worker was typed, not only this attempt's merge: a
    delivery refused before typing (a pane not ready) is retried, and the
    retry's merge finds main already in;
  - the dispatcher's fork of a re-assigned objective's ephemeral task from
    the work its predecessor left (docs/fleet-architecture.md §10.4), before
    its Start, when nothing of the agent runs: the branch is created at that
    work's last checkpoint and main merged into it cleanly, or, on a
    conflict, into the workspace mounted for it, the markers committed (a
    plain commit, recorded `base_merged` with no file, so the merge stays
    pending and the Start's mount keeps it) and the workspace unmounted.
    The Start's prompt says what the merge did.

  A clean merge is a merge commit recorded as `artifact.committed`
  (`base_merged`, its files) and then pushed at once (a push that fails
  stays queued and is retried, above). A record whose append failed
  is written at the agent's next merge, read back from the branch head (a
  two-parent "spawn: merge main" commit; the record's key makes a repeat a
  no-op). A content conflict writes the merge
  with conflict markers into the directory and leaves `main` pending under
  `<root>/.merge/<agent>`: the checkpoint after the last marker is gone
  takes `main` as its second parent (a checkpoint with markers still in is a
  plain commit, and the merge stays pending), and is gated and landed like
  any other. Until then no newer `main` is merged: markers never stack. It
  is recorded as `merge.conflicted {files, marked: true}`. A conflict
  markers cannot show (a file deleted on one side and changed on the other,
  a rename, a binary file) changes nothing but a copy of `main`'s version of
  each such file under `.spawn/main/` in the workspace, and the note or the
  task text tells the worker, who cannot run git, to make each file exactly
  `main`'s version (or delete it where `main` has none); recorded as
  `merge.conflicted {files, marked: false}`. `.spawn/` is never committed and
  a mount exports the workspace afresh, so the store records the copies
  (`main`'s commit and the files) under `<root>/.main-copies/<agent>`, and
  every mount (a resume after an engine was lost, a host restart) puts them
  back until the branch contains that `main`. The record follows `main`: a
  start's or resume's clean-only merge that finds the unmounted branch in
  conflict with a newer `main` rewrites an open record for that `main` (or
  removes it when markers would show the conflict), so the mount after it
  restores the versions the conflict is with. A version the store cannot read or
  a copy that cannot be written is a failure of the merge or the mount,
  never a file `main` does not have, and no record is written for it. An agent with no workspace on
  the integrator's host gets no merge, and its note says so.
- **Work set aside**: a resident keeps its branch from task to task, so the
  work of a task cancelled while it was delivered (by `spawn task cancel`,
  the supervisor, the integrator's abort over budget, or the closure rule)
  would otherwise stay in its workspace, the next task would start on top
  of it, and in a gated mission the next task's candidate would carry it
  into a landing under another objective's name. Before the resident gets
  anything else, the dispatcher (spawn-cli's `set_aside`) puts a new commit
  on top of its branch whose tree is the checkpoint the task started from:
  the agent's latest `artifact.committed` before the task's first delivery
  was accepted, the merge of `main` typed just before it included (and a
  start's or resume's `base_merged`, recorded before `task.delivered`). It
  runs only while nothing of the agent writes the branch, after the
  dispatcher's Stop took the final checkpoint, under the branch's lock
  (`set_aside`, routed like `merge_base`; a resident revived since, whose
  notice is typed in, is asked again under the lock whether it is idle at
  its prompt, `set_aside_when`, and one found busy keeps its workspace as
  it is): a mounted directory holding
  what no checkpoint took is committed first, the directory moves to the
  start's tree the two-tree way, then the branch moves by compare-and-swap.
  Nothing is rewound (pushes are never forced, and the integrator requires
  the published branch to descend from the latest checkpoint), and nothing
  is lost: the work is the set-aside commit's parent, and the worker's
  notice names both commits. The set-aside is recorded as
  `artifact.committed` (`set_aside`, key `set-aside:<task>`, so it is made
  once) and pushed like any checkpoint. The branch moves before the record:
  when the append fails, the next pass asks the store again, which answers
  with the set-aside already at the branch head (its message names the
  task) and writes nothing, so that pass records and pushes it (a
  checkpoint that landed on top meanwhile is set aside by a set-aside of
  its own, and that one is recorded). A merge pending its markers is set
  aside with the work. A file over the cap ("Files over the cap") is in no
  snapshot, and nothing says which task made it: a set-aside leaves it in a
  mounted directory where it is, and the notice says such files stay. Only an
  oversized file at a path the start's tree holds a file at makes way, because
  the two-tree update would refuse: `D6Workspace::make_way_for_start` moves it,
  never deleting it, to
  `.spawn/set-aside/<the commit that keeps the work>/<path>` (in the
  workspace only, like any file over the cap). Special files (FIFOs, sockets,
  devices) fail closed during the workspace scan instead of being silently
  skipped or deleted.
- **A merge that loses the branch race**: when another writer moved the
  branch between the merge's directory update and its compare-and-swap,
  the directory follows the head that won by the same two-tree update
  (merge tree to the winner's tree), so the next checkpoint does not commit
  the lost merge as edits. When that is refused (a file the two sides
  differ in changed in the workspace meanwhile) the workspace is marked
  **stale** (`<root>/.stale/<agent>`). It keeps its work: each checkpoint of
  a stale workspace publishes its snapshot to `wip/stale/<agent>` in
  `RefLedger` (`D6RefKind::Wip`; first parent the branch head, second the
  snapshot before it — replacing the retired git store's
  `refs/spawn-stale/<agent>`), never to the branch, and answers
  `WorkspaceStale`; merges of `main` are refused. A mount or an unmount
  records that snapshot before it replaces or removes the directory, and
  fails, changing nothing, when it cannot. The Bridge ends an execution whose
  workspace answers `WorkspaceStale` (its state is kept, so the unmount loses
  nothing) instead of retrying; the next start mounts the branch head afresh.
  What the snapshot holds is not merged back: a person or the supervisor takes
  what they need from `wip/stale/<agent>` (it is never pushed or landed).
- **Ending an execution**: terminal killed, final checkpoint, workspace
  unmounted, then `execution.ended`. The kill comes first and returns only
  once the runner and every process it started have exited
  (`TerminalHost::terminate`; the Herdr host closes the terminal via RPC —
  `terminal.kill` / `terminal.rm` in `herdr-core` or `pane.close` /
  `workspace.close` in `herdr` — waits up to 5 s (`HANGUP_WAIT`) for the
  runner leader's session processes to exit, sends survivors SIGKILL and
  waits 2 s more (`KILL_WAIT`), then sweeps any detached straggler processes
  still beneath the workspace). That wait runs on a thread of its own, off the
  Bridge's serial loop (`TerminalHost::terminate_waits`, backlog P7): the
  end is pending, not failed, until the kill is done, each tick reading it
  (50 ms in line first, so a terminal already gone ends in the same tick;
  a Bridge that goes away, the loop's exit or a Bridge built again after a
  store outage, first waits up to 10 s for its kills still under way, since
  a kill abandoned mid-wait is never waited for again);
  meanwhile the stop, and any other command to that session but a
  discard, waits and is claimed again (an input then fails once the end is
  done, never typed into the dying terminal; a start or resume goes on),
  and the loop serves every other session. Each kill's wait is logged
  (`spawn loop: <session>: the kill of <terminal> waited N ms for its
  processes`). A stopped engine writes until it is gone: with the
  checkpoint first, a line it wrote after the checkpoint was deleted by the
  unmount (028's stop, 2026-11-09). Now nothing it writes can land after
  the final checkpoint. Every end goes this way: a stop, an exit, a lost
  runner, an abandoned start. A terminal that vanished on its own (the Herdr
  daemon exited, or the terminal was killed outside the Bridge) is waited for
  too: the host records the runner's leader pid and start time at start (a
  private per-terminal record under `$XDG_RUNTIME_DIR`, e.g.
  `spawn-hc-<uid>/` for `herdr-core`), and when the server is no longer
  answering `herdr-core`'s `terminate` sends `SIGTERM` directly to the
  recorded session (`signal_sessions`) before `wait_sessions_gone`, so a runner
  still exiting, or one that ignores hang-up, is waited for or killed
  before the checkpoint (backlog P6). A record whose pid now belongs to a
  process that started at another time names nothing. Detached processes
  (`setsid`, `nohup`, background updaters) whose working directory is still
  inside the workspace are swept by `end_stragglers` (`SIGTERM` then
  `SIGKILL` via pidfd) before the checkpoint; a detached process outside the
  workspace is not swept. A runner that outlives the kill and the
  SIGKILL fails the attempt: no checkpoint and no unmount while it may still
  write, and the attempt counts toward the stall below like a failed
  checkpoint (`execution.end_stalled`'s `error` then names the kill). The
  workspace holds the only copy of
  what the execution did not commit, so it is unmounted only after the final
  checkpoint commits, or on a `discard` command. A final checkpoint that
  fails keeps the execution and its workspace and is tried again each tick;
  after 20 failures (`END_ATTEMPTS`) the end is stalled:
  `execution.end_stalled {cause, exit_code, failures, error}` is
  recorded and warned once, the Observer marks the session BLOCKED with
  attention `end_stalled` (the fleet view and the supervisor's digest show
  it), and the checkpoint is retried every 30 s (`END_RETRY_MS`) by the
  Bridge's clock, also after a restart, until it commits. A plain `stop`
  does not change that. `discard` (`{"type":"discard"}`, a person's or the
  supervisor's decision) tries the checkpoint once more and unmounts even if
  it fails, losing what was not committed.
- **When an execution has ended** (issue #15): its runner wrote its exit
  status (`exited`), or no runner the Bridge started runs it any more
  (`lost`): its terminal is gone, or is there and hosts no runner. A
  terminal of the execution's name can outlive its runner — historically an
  issue when a dead pane or a restored shell fooled naive liveness checks,
  leaving the Bridge treating the execution as running forever while the
  log's guard refused every new start. On the Herdr host (`herdr-core` /
  `spawn-hc`, or `herdr`), `TerminalHost::runner` and `TerminalHost::runners`
  verify the Herdr server identity, live terminal/pane state (`terminal.list`
  / `pane.list`), and the recorded runner leader pid and start time
  (`record.leader.alive()`). A missing server or terminal answers
  `Runner::Gone`; a live terminal whose recorded runner pid is gone answers
  `Runner::Untracked` with evidence naming the terminal/pane address and
  missing pid. Anything else than `Runner::Running` settles as `lost`, and
  its `execution.ended` carries `evidence` of what the host saw. The end is
  the one above: terminal killed
  (the restored shell too: no untracked engine is ever adopted), final
  checkpoint, unmount, record. A start, a resume and an input settle such an
  execution before they act (`Bridge::settle`), instead of failing on it
  until a later tick: a start or resume then goes on, an input fails once
  (it needs a running engine) so the normal resume path applies; a stop
  ends it as `stopped`, with the same evidence. The Bridge's view of what
  runs changes only by folding the log (an end it wrote is read back
  before the execution leaves its view), and when that view runs nothing
  for a session, a command asks the log for the session's open execution
  (`EventLog::open_execution`, the guard's own rule: the latest
  `execution.started` with no Bridge-written `execution.ended` after it)
  and follows it again, with a warning: a view that missed a record cannot
  answer "runs no execution" while the log refuses every start. At a
  restart, a recorded mount whose start the view did not read is no
  orphan when the log holds that execution open: it is kept and the
  execution followed again.
- **Workspace identity**: a workspace has one name, the one its engine
  sees. The Herdr terminal host starts the terminal in the workspace (`cwd`
  passed to `terminal.run` in `herdr-core` or `workspace.create` in
  `herdr`), the kernel resolves
  every symlink on the way, and Claude Code files its transcript under the
  resolved working directory (every character but ASCII letters and digits
  replaced by `-`). So the workspace root is resolved through its symlinks
  once, where it is configured (`spawn_host::canonical_root`, from
  spawn-cli's `workspace_root` and in `D6Workspace::new`, the store that
  mints workspace ids), and the mount, the pane's working directory, the
  workspace id, the runner's exit file (`.spawn/exit-<execution>`) and the
  transcript path all derive from that one id. A root reached through a
  symlink (the reporter's `/home` -> `/data00/home`; on macOS `/tmp` and
  `/var` are links to `/private/...`) used to give each workspace two
  names, and the Bridge watched a transcript no engine wrote: no turn read,
  no report collected. Everything else that names a workspace by path
  (main merged into a workspace, set-aside, report collection, the
  delivery marks, the mirrors under `.sources/`) builds it from the same
  configured root, so the names agree. **Records from before**: an
  `execution.started` or a mount step written by an earlier version names
  the workspace under the root as configured. On a host whose root is no
  link the two are the same string and nothing changes. On a host whose
  root is reached through a link, `WorkspaceStore::canonical` maps such an
  id onto the resolved root (its old root, the id's path minus the branch,
  resolves to the store's root), the Bridge reads every execution's
  workspace through it (so an execution started before the upgrade is
  followed where its engine writes, its transcript read at the first tick
  after the restart), and `D6Workspace::checked_path` accepts it for a
  checkpoint, a merge or an unmount.
- **Landing**: text only, from what the agent published. The candidate is
  the source's `refs/heads/spawn/<agent>`, the branch the pusher publishes,
  fetched into the integrator's mirror as `refs/spawn-integrate/<agent>`,
  never into `refs/heads/<agent>` (on the Bridge's host that branch is the
  Bridge's, and the integrator never moves it). The integrator never commits
  a mounted workspace, so it works the same on a host that never ran the
  agent, and a file written after the last checkpoint, never pushed, does
  not land. **Stale pushes do not land**: the pushed head must be the commit
  of the agent's latest `artifact.committed` event (its last checkpoint or
  merge of `main`) or a descendant of it. A push that lags (behind it,
  diverged from it, or no `spawn/<agent>` at all while the agent has a
  checkpoint) is fetched again for up to 12 s (the pusher pushes a branch at
  most every 5 s), then gated `stale`: the gate does not run, the task goes
  back to `reported` (`accepted` under review), no rejection is counted,
  nothing reaches the worker, and a later pass judges again once the pusher
  has caught up. An agent with neither a checkpoint nor a pushed branch is
  rejected ("the worker has no branch to land"). **A report is judged
  against the checkpoint of the turn that produced it.** The dispatcher
  collects a report only once the session's latest turn event in the log is
  a turn's end (`turn.stopped` or `turn.failed`, not a newer
  `message.received`; a ready screen alone is not enough), with the worker
  live, no command open and its latest judgement `TurnStoppedIdle`. A
  judgement with no model answer (no model judge, or the judge unavailable)
  may be older than the turn's end, since the Observer writes it again only
  when its verdict changes; a model's answer is written for every new
  situation, so a stale one waits for the model's judgement of the turn. A
  report that is still a draft is not taken at all (a template placeholder,
  a line that is only `(pending)`, `TBD` or `TODO`, an Outcome that says
  draft or in progress): the file stays, the task stays delivered, and the
  worker is told once per content (`task.report_unfinished`,
  [fleet-architecture.md](fleet-architecture.md) §10.1). Its `task.reported`
  record names in `commit` the agent's latest checkpoint read with that
  turn's end (`spawn_task_reported(task, report, commit)`; null only when
  the agent has no checkpoint at all, and from the two-argument form). The
  pushed head must also be that commit or a descendant of it, or the task
  is gated `stale` as above; a report that names a commit is never judged
  for lack of a checkpoint (the branch pushed at the mount is only the
  task's base). A report with a null commit is judged by the rule above
  alone. So only a source that is a
  directory on this host has its agents' work landed: a gate on any other
  source is refused when it is configured, and a mission gated on one
  before that is halted by the integrator. The
  rest is unchanged: a branch behind a moved `main` lands as the merge by
  `main`'s merge rules; one that conflicts with it is gated `conflict` after
  `main` is merged into its workspace (above); one whose merge is clean as
  text but fails the gate, while the head alone passes it against its
  merge-base with `main`, is gated `incompatible` and sent back the same
  way, not counted as a rejection (fleet-architecture.md §10.3); one whose
  check-tests.sh failures are all the host's (connection errors to the test
  database, or database errors while the test database's log,
  `SPAWN_TEST_DATABASE_LOG`, shows a crash during the gate) is gated
  `host_fault`: no verdict on the work, never counted, the task left where it
  was and judged again after a backoff from the record's `due_ms`, two in a
  row escalated to the supervisor; or one whose own base disagreed with
  itself (a scenario of it exited 1 and then 0, before any candidate code
  ran) is gated `host_fault` with the evidence `base_disagrees`, never
  counted, judged again after the same run's backoff and alerted at three in
  a row in the record itself (fleet-architecture.md §10.3); marker blocks in the files
  the branch changes are gated `conflict`, a pending merge of `main` (it lives with the workspace
  directory, on the Bridge's host) blocks judging when that directory is on
  the integrator's host, and its markers, once checkpointed and pushed, are
  caught by the marker check wherever the integrator runs. The gate judges
  the candidate; the integrator moves `main` by a compare-and-swap push. A
  branch head an earlier version wrote with a `Spawn-Large` trailer lands
  without it: the landing commit's message is the integrator's.

  **A landing is one commit per task on `main`'s first-parent line.** Every
  landing, also of a branch that already contains `main`, moves `main` by
  exactly one new merge commit C, never by a fast-forward to a worker's
  commit: first parent the `main` the gate judged against (the task's base),
  second parent the pushed head that was judged. C's tree is the head's when
  `main` is its ancestor, and the merge by `main`'s merge rules otherwise.
  C is built before the gate runs: the gate judges it, `task.gated` names it
  in `candidate`, the push moves `main` to exactly it, and `task.landed`
  names it in `to`. Its message is the integrator's, written from the record
  alone (never from a workspace), and says what landed: the first line is
  the objective's title (the brief's first line) with the objective and the
  task, `Greet the harbour (objective 7, task 42)`, or, for a task without
  an objective, the brief's first non-empty line and `(task <id>)`; after a
  blank line, the report's `## What changed` section (the whole report when
  it has none), at most 3000 characters, with any line of it that could
  read as a `Spawn-` trailer indented; last, the trailers `Spawn-Task`,
  `Spawn-Objective` and `Spawn-Head` (the judged head). Author and committer
  are `spawn-integrate`, unsigned. So `git log --first-parent main` reads one
  line per landed task, `git bisect start --first-parent` (git 2.29+) visits
  only landings, each one gated (a plain bisect may stop on an ungated
  checkpoint: the price of keeping the history), and `git revert -m 1 <C>`
  undoes exactly one task. The worker's checkpoints stay reachable from
  `main` through the second parents, off that line, so a reverted objective
  comes back as a new task from the current `main` (or by reverting the
  revert), never by merging the same branch again. It is a merge and not a
  squash so that no other ref has to keep the history, and so that the
  worker's head is in `main`: the next merge of `main` into its branch is
  clean, where after a squash every later merge would see the same change
  from both sides.

## Workspace backends

Every workspace a process mounts (the default repository's, every mission's,
the one-shot stores of a merge of main or a set-aside) runs on the single
supported Pure-D6 backend (`d6`, validated by `SPAWN_WORKSPACE_BACKEND`).
`D6Workspace` sits behind `spawn_host::LocalWorkspaceStore` and satisfies the
shared `WorkspaceStore` contract (`spawn_core::contract::workspace_store`):
`mount_when` and `unmount_when` ask the caller under the branch's lock,
`is_mounted` and `hold` keep the same semantics, and a set-aside follows one
rule, step by step ("Work set aside" above: the start must be an ancestor; a
mounted workspace's work is checkpointed first; a new snapshot with the
start's tree goes on top; asked again with the same message, the same answer
and nothing written; the branch moves by compare-and-swap). Checkpoints,
merges, and set-asides all advance immutable D6 Merkle snapshots in `.d6/cas`
and transactional refs in `RefLedger` (`spawn_refs` + `refs.journal`),
exported at the external Git border via `GitBorderAdapter`.

| `SPAWN_WORKSPACE_BACKEND` | Backend | A workspace is | Where it fits |
| --- | --- | --- | --- |
| `d6` (unset or empty) | D6 (`docs/d6-cas-v1.md`) | content-addressed Merkle workspace (`D6Workspace`) backed by `.d6/cas`, optional bounded `tmpfs` L1, and PostgreSQL `RefLedger` (with `GitBorderAdapter` export) | the default and only supported runtime backend |

The choice is made in one place (`spawn_host::WorkspaceBackend::parse_strict`), which the CLI uses as it is. Anything else in `SPAWN_WORKSPACE_BACKEND` (including retired `git`, `auto`, `cow`, `overlay`, `d6-shadow`) is refused fail-closed at start, never falling back silently. `spawn loop` logs the active `d6` backend under `<root>`, and `spawn mission show` reports `workspace_backend` (`configured`, `active`, `root`), or `error` when startup would refuse; it reads only the environment and the root's marker without creating directories.

**One backend per root.** The first process that runs workspaces on a root claims it: `<root>/.spawn-workspace-backend` writes `d6`, linked atomically into place beside any `.d6/` store, and opening PostgreSQL-backed stores binds and checks `<cas>/.gc-fence`. Every later process (`spawn loop`, `spawn tick`, a set-aside, a merge of main) asking for a retired backend or opening a root with retired markers (`git`, `auto`, `cow`, `overlay`, `d6-shadow`), unmarked legacy directories (`.cow/`, `.overlay/`, `.d6-shadow/`), or unmarked legacy per-agent `.git` workspace checkouts refuses fail-closed at start with nothing written. To migrate a pre-Purge-1 `git` root, start on a fresh `SPAWN_WORKSPACE_ROOT` (preserving `.sources/` and `.transcripts/`) or run the two-step bridge through `5fc1aeaa` documented in [`docs/upgrading.md`](./upgrading.md), and use `spawn storage {reconcile,gc,verify-bundle}` for CAS/ledger recovery and backup verification.

The size cap (`SPAWN_MAX_FILE_MB`, "Files over the cap" below) applies to `d6` checkpoints.

### Three filesystem-isolation states (bwrap / container / direct)

Every engine pane runs in one of three filesystem states, selected by
`SPAWN_ENGINE_VIEW` in [`crates/spawn-cli/src/runtime.rs`](../crates/spawn-cli/src/runtime.rs)
(`engine_view`); an unset, empty or invalid value is read as `required` (the
safe side), and the choice is built in
[`crates/spawn-host/src/engine_view/`](../crates/spawn-host/src/engine_view/mod.rs).
The boundary uses Linux namespaces and bind mounts only — **no FUSE** — and
the immutable CAS object store is never exposed writable to an engine in any
state.

| State | `SPAWN_ENGINE_VIEW` | Boundary | What the engine can write |
| --- | --- | --- | --- |
| **`bwrap` (default)** | `required` (unset) | `BwrapView`: `bwrap --ro-bind / / --unshare-pid` with credential/sibling-engine/runtime/`/tmp` masks (tmpfs or empty 0444 files) and writable binds added last | only the isolated workspace at its exact path and its own engine home (its private 0700 `TMPDIR` inside it), plus validated `SPAWN_ENGINE_VIEW_WRITABLE` extra mounts that cannot overlap a mask or the view private dir |
| **optional container** | `container` | the outer container runtime is the boundary; `ContainerView` is the nested-`bwrap` fallback when the outer container blocks user/mount namespaces, and it fails closed on a bare host | per-engine 0700 `TMPDIR`/runtime under the engine home, scrubbed engine env; the outer container's mount plan decides the rest |
| **controlled direct** | `off` | none: the owner's explicit choice for a trusted run (engines that carry their own deny rules, e.g. Claude Code with its settings) | whatever the invoking user can; one warning line is logged at startup |

In the default `bwrap` state the whole host root is bound read-only, so the
CAS store (under the loop/root data directory) is visible only read-only
through that root bind; the writable workspace is a separate D6 workspace
whose files are materialized from the immutable CAS with
[`clone_or_copy`](../crates/spawn-host/src/reflink.rs): a `FICLONE` reflink
when CAS and workspace share a filesystem, and a full byte copy when they do
not (`EXDEV`/cross-device is detected per device pair and cached). Workspace
files are therefore never hard-linked into CAS across disks (or at all as a
materialization path), so a cross-disk move cannot invalidate a link and a
workspace write can never mutate a CAS blob. All opens use `O_NOFOLLOW` and
exclusive creation, so symlink swaps and pre-existing targets are refused.

In the container state the reference launcher
[`deploy/docker/run-inherit.sh`](../deploy/docker/run-inherit.sh)
(`deploy/docker/Dockerfile`, non-root `spawn` user,
`SPAWN_ENGINE_VIEW=container`) mounts only the dedicated data directory
read-write at `/var/lib/spawn` (Spawn's own state and its write-once CAS),
an optional isolated repository read-write at `/repo`, an optional config
read-only at `/etc/spawn/spawn.toml`, and host toolchains/`.cargo`/`.rustup`
and a credential-scanned `.gitconfig` read-only. It never bind-mounts the
live controller root (`~/.local/share/spawn-rsi`), a compute node's
`/data*/spawn-node` state, the host CAS as a separate writable mount,
`~/.ssh`, or the node key. The mount policy and the image's build packages
are pinned by the no-daemon contract test
[`deploy/test-docker-boundary.sh`](../deploy/test-docker-boundary.sh)
(`--dry-run` plan assertions); the `ContainerView` fail-closed and
wrap-isolation behavior is pinned by the unit tests in
[`crates/spawn-host/src/engine_view/container.rs`](../crates/spawn-host/src/engine_view/container.rs)
and the broader `engine_view` suite. On a host where nested `bwrap` works
inside the container (permitted user namespaces), `required` still builds the
stronger namespace view first and only falls back to `ContainerView` on the
namespace-block signature.

### Shared host build caches (`SPAWN_SHARED_BUILD_CACHES`, PR #180)

Opt-in and disabled by default (`SPAWN_SHARED_BUILD_CACHES` unset or
`0|false|no|off`; explicit invalid toggle values are refused fail-closed in
[`crates/spawn-cli/src/runtime.rs`](../crates/spawn-cli/src/runtime.rs)). When
enabled via `SPAWN_SHARED_BUILD_CACHES=1|true|yes|on`, Spawn uses
`<workspace_root>/.caches` (requiring a valid absolute non-root workspace
root); setting `SPAWN_SHARED_BUILD_CACHE_DIR=<abs-dir>` enables the shared
cache explicitly at that validated directory unless `SPAWN_SHARED_BUILD_CACHES`
explicitly turns it off. Path validation rejects relative paths, `..`
segments, control characters, bare system directories (`/`, `/tmp`, `/var/tmp`,
`/etc`, `/run`, ...), sensitive subtrees (including `/run/keep*` and
`/var/run/keep*`), `$HOME` itself, and symlinks resolving into forbidden
paths.

- **Managed toolchain environment & subdirs:** Eight zero-secret toolchain
  cache environment variables are materialized and exported to agent panes:
  `ZIG_GLOBAL_CACHE_DIR` (`zig`), `CCACHE_DIR` (`ccache`), `UV_CACHE_DIR`
  (`uv`), `SCCACHE_DIR` (`sccache`), `PIP_CACHE_DIR` (`pip`),
  `NPM_CONFIG_CACHE` (`npm`), `GOMODCACHE` (`go-mod`), and `GOCACHE`
  (`go-build`). Any non-empty caller-supplied override for an individual tool
  variable is preserved as-is.
- **Sandbox mounting:** When active, the validated cache root is added as a
  deduplicated writable `ExtraMount` in `ViewConfig` for both `BwrapView` and
  `ContainerView`, without weakening the `$HOME` allowlist or secret masks.
- **Extent accounting & diagnostics:**
  [`build_cache_roots_for`](../crates/spawn-cli/src/storage_bytes.rs) includes
  the active shared cache directory (when present on disk) in `host.storage_bytes`
  `build_cache` extent measurements, canonically deduplicated against
  `$XDG_CACHE_HOME` / `$HOME/.cache`, Bun install cache, and pnpm store.
  `spawn doctor [--json]` checks configuration strictly read-only (never
  creating directories and redacting secrets in any invalid-config error) and
  emits `shared_build_caches: {enabled, status, path, exists, writable,
  managed_env_vars, error}`.

## Files over the cap

- **The cap.** One file in a checkpoint is at most `SPAWN_MAX_FILE_MB` MiB
  (default 100; anything but a positive number is the default,
  `spawn_host::workspace_rules::max_file_bytes`). The cap bounds what a single
  workspace checkpoint ingests into `.d6/cas`: at or below the cap, a large
  or binary file is an ordinary content-addressed blob in `.d6/cas`, kept
  across remounts and forks like any other. Separately, at the external Git
  border, `GitBorderAdapter` and Git OID projection switch from raw Git blobs
  to `spawn-pointer-v1` pointers at the fixed format constant
  `spawn_cas::GIT_POINTER_THRESHOLD` (`100 MiB`: raw blobs for `<= 100 MiB`,
  `spawn-pointer-v1` pointers for `> 100 MiB`), regardless of
  `SPAWN_MAX_FILE_MB` — the two thresholds coincide only at the 100 MiB
  default (so raising `SPAWN_MAX_FILE_MB` above 100 still exports `> 100 MiB`
  CAS blobs, as well as any `> 100 MiB` file retained from `main`, as
  `spawn-pointer-v1` pointers at the border).
- **Over it.** During a D6 checkpoint scan
  (`D6Workspace::filter_oversized_collecting_meta`), any regular file whose
  `symlink_metadata` size exceeds `max_file_bytes` is filtered out before blob
  hashing and CAS ingestion, and the checkpoint proceeds with everything else:
  it never fails because of a large file. The file stays in the workspace, on
  no branch, and is lost when the workspace is unmounted. A file over the cap
  that `main` (or a pending merge's `main`) already holds in its tree came
  from the source and is retained: leaving it out would delete it from `main`
  when the branch lands.
- **Special files.** A FIFO, a socket, or a device in the scanned workspace
  tree is never opened (the scanner inspects entries with `symlink_metadata`,
  so an unread FIFO cannot block the loop) and fails the checkpoint closed
  immediately (`CasMerkleStore::scan_workspace_tree_with_pending` returns
  `D6StoreError::InvalidInput`, `"unexpected non-regular filesystem object"`;
  verified in `crates/spawn-host/src/audit.rs`). (The retired pre-Purge-1 git
  store instead excluded special files from `git add`.)
- **The agent is told once.** The checkpoint records the files it left out
  in `<root>/.oversized/<agent>` (NUL-separated: told or not, size and
  optional `sha256:` digest, path);
  `WorkspaceStore::notices` returns each one not yet told, changing
  nothing. The Bridge logs each notice as a tick warning and puts it before
  the next prompt it types for the session; once that typing is recorded it
  marks them told (`WorkspaceStore::notices_told`). The record is on disk,
  not in the Bridge's memory, so a restart between the checkpoint and the
  prompt loses no notice (at worst one is told twice). A file that drops under the cap
  is forgotten, and told of again if it grows past it again.
- **Old checkpoints.** An earlier pre-D6 version kept files over 8 MiB in a
  separate chunk store and named them with a `Spawn-Large: <hash>` trailer on
  the checkpoint commit. Pure-D6 has no legacy `Spawn-Large` chunk store, so a
  branch whose head carries that trailer is refused at mount
  (`FilesOutsideGit`, naming the trailer, checked in
  `D6Workspace::refuse_files_outside_d6`): its tree is not the whole
  workspace. The live fleet had no such commits when the legacy store was
  removed.

## The engine's runtime files

The engine writes files for itself in its working directory, the
workspace: Claude Code keeps its session's scheduler lock in
`.claude/scheduled_tasks.lock`, its worktrees under `.claude/worktrees/`,
and more. They are the engine's state, not the project's, and a checkpoint
that took them landed them in `main` (Supply PA's `main` got
`.claude/scheduled_tasks.lock` from `spawn checkpoint exec_212`, 5a386e2).

- **The list** is the engine's own (`ENGINE_RUNTIME_FILES` in
  `spawn_host::workspace_rules`, re-exported as
  `spawn_host::ENGINE_RUNTIME_FILES`): the paths Claude Code (2.1.318) writes
  to a checkout's `.git/info/exclude` under `# claude-code-runtime`, at any
  depth: `.claude/scheduled_tasks.lock`, `.claude/scheduled_tasks.json`,
  `.claude/routines/.state/`, `.claude/worktrees/`, `.claude/checkpoints/`,
  `.claude/mailbox/`, `.claude/agent-registry.json`,
  `.claude/agent-memory-local`, `.claude/first-run`,
  `.claude/assistant-daemon-state.json`; and `.claude/settings.local.json`,
  the local permissions Claude Code writes when a person allows a tool,
  which a project never commits. A workspace has no `.git`, so
  Claude Code writes those rules nowhere there. The live workspaces held
  only the lock when the rule came in. A new engine version that writes
  another file means a new entry. `.claude/scheduled_tasks.json` holds the
  engine's durable schedule (`CronCreate` with `durable`), so such a
  schedule lasts only as long as the workspace stays mounted.
- **Never added.** Every D6 checkpoint scan
  (`CasMerkleStore::scan_workspace_tree_with_pending`) filters them out in
  Rust via `matches_engine_runtime` before consulting `.gitignore` or
  `.git/info/exclude`, so no project ignore rule decides it: a project with
  no `.gitignore` entry for them, or one that re-includes one, commits none.
  After applying tree mutations,
  `CasMerkleStore::verify_no_ignored_untracked_leaks_with_pending` verifies
  fail-closed that no untracked `ENGINE_RUNTIME_FILES` entry entered the
  candidate Merkle tree (`D6StoreError::IgnoredLeak`). Nothing is written
  into the mirror or the workspace for this rule, and there is no Git index
  to reset: each checkpoint derives the next Merkle tree directly from the
  scanned workspace against the parent snapshot (`base_tree`), `main_tree`,
  and any `pending_main_tree`. The rest of `.claude/` is the project's and is
  committed as usual: `.claude/settings.json`, agents, commands, skills, and
  a file that only looks like one (`.claude/worktrees.md`). The files stay in
  the workspace (the engine holds them) and go with it at the unmount.
- **A runtime file the project tracks**, one the branch and `main` both
  hold, is committed like any tracked file (just as a tracked file overrides
  an ignore rule): the engine's edits to it, and its deletion.
  Spawn never removes one from `main`: the owner does (`git rm --cached`
  and an ignore rule, as for Supply PA, 37641e9). While a merge of `main`
  waits on its markers, `scan_workspace_tree_with_pending` counts the branch
  with `pending_main_tree`, so a runtime file `main` added in the merge stays
  and one it removed stays out.
- **One only the branch holds** leaves the branch at its next checkpoint:
  one a checkpoint from before this rule committed (`main` never had it),
  or one the owner has since removed from `main`. The landing then changes
  nothing in `main` for it and does not conflict on it (the owner's
  removal against the engine's edits would be a modify/delete conflict).
  The engine's file stays in the workspace.
- **Cost.** Under pure D6, runtime-file filtering runs entirely in-process
  with zero `git` subprocesses: `matches_engine_runtime` checks each scanned
  relative path in memory against the 11-entry `ENGINE_RUNTIME_FILES` slice
  alongside the already-loaded `base_tree` / `main_tree` / `pending_main_tree`
  maps, and unchanged clean trees skip the post-mutation leak scan via
  `D6Workspace::is_verified_clean`. *(Historical pre-Purge-1 `5fc1aeaa` Git
  workspace baseline, retired in Purge-1: the deleted git store ran an extra
  `git ls-files --with-tree=<parent>` subprocess plus 16 exclude pathspecs,
  measured on a 321-file tree at 17–18 ms vs 13–15 ms unchanged and 21–22 ms
  vs 17–18 ms with one edit; see [storage-benchmark.md](storage-benchmark.md)
  for D6 benchmarks.)*

## The transcript archive

Claude Code's transcript of a native session (one JSONL file under its
projects directory) is the agent's history: `--resume` reads it, and the
Bridge derives the session's events from it. It is not Spawn's to keep.
Claude Code deletes old transcripts (its `cleanupPeriodDays` sweep runs at
every engine start, over the projects directory the owner's own sessions
share), and the format is the engine's. So Spawn keeps its own copy
(`spawn_core::transcripts`, the `TranscriptArchive` port, a local directory
adapter in `spawn_host::transcripts`):

- **Where.** `<root>/.transcripts/<agent>/<native session>.jsonl`, beside
  the workspaces, on the host that ran the engine.
- **When.** On every pass of the Bridge on which a live execution's
  transcript was read growing (the watch told of a write, or the file is
  read on every pass), so a model call of a turn that is still running is
  archived within a pass of being written, not when its turn ends; and at
  the end of each execution, after its terminal is killed and before its
  workspace is unmounted. The Bridge reads (through the terminal host) what
  the file gained since the latest copy and appends it, each append made
  durable (`fdatasync`, and the directory for a new file). A pass on which
  nothing was added copies nothing and reads nothing. A failure is a tick
  warning, said again only when it changes; the copy is made again on
  every pass until it succeeds, an ended execution's too (a full disk, an
  archive directory it cannot write), and across a restart of the loop:
  what is still to copy is read back from the progress records below and
  the log, never kept only in the loop's memory.
- **Progress.** Beside the archive, `<root>/.transcripts-progress/<agent>/
  <native session>.json` holds one record per native session
  (`spawn_core::transcripts::ArchiveProgress`, replaced whole on each
  change, durable once its execution ended): the execution, whether it was
  live, until when its transcript is known (`known_ms`: the time of the
  read, less 2 s for a line stamped before it was written), the archive's
  length, and the time of the first line the archive lacks (`behind_ms`)
  when a copy failed. A live execution's record is written again every
  2 s while only `known_ms` moves. The records are not in the archive: the
  archive's files are still the transcripts' bytes alone.
- **Settling.** The scorecard's cost reads the archive only, so a window's
  cost may grow after its end while the archive lacks a call made before
  it. `spawn scorecard --json` and `/api/scorecard` say `settling: true`
  exactly while some record holds the window open: a line before the
  window's end is not archived (`behind_ms` before it), live or ended, or
  the execution was live and its transcript has not been known since the
  window's end. An idle or ended execution with everything before the
  window's end archived holds nothing open, and a call after the end holds
  nothing open. It is told from these records, not by age; the records are
  read before the archive, so a window read as settled already has every
  line before its end, and reads the same figures afterwards.
- **Where the tokens begin.** The archive's tokens begin at its oldest
  model call; a window that starts before it has no tokens from before
  it. `spawn scorecard --json` and `/api/scorecard` say `tokens_short:
  "window"` when the window starts before its oldest call (or the
  archive holds none), `"previous"` when
  only the previous window does (its figures and the trends are short),
  and null when the archive reaches back past both starts;
  `tokens_from_ms` is that oldest call when the tokens are short, else
  null. The text form says it on its header line, and the page under the
  window (web/src/tokenReach.ts). It is told from the archive, never from
  a window's lack of calls: a file last written more than a day before
  the previous window's start (and so not read) holds lines from before
  it, and the archive then reaches back past both; otherwise every file
  is read and its oldest message is where the tokens begin. The figures
  are the same either way: these fields say only that they are short.
- **The cost record.** Each time `spawn loop` starts it counts, beside its
  passes, every assistant message the archive holds and the cost record
  (`spawn_cost_messages`) lacks (objective 048; docs/fleet-architecture.md
  §3.5): the archive alone, one agent at a time, the files marked in
  `spawn_cost_archive_files` (length and modification time when counted)
  not read again while they are unchanged.
- **Never overwritten.** The file is append-only. The Bridge compares the
  last 4 KiB it copied with the file at the same place: a file that shrank,
  or whose bytes there differ (rewritten, replaced), is copied whole as the
  next copy, `<native session>.<n>.jsonl`, and the earlier copies stay as
  they were. An append to a copy at any length but its own is refused.
- **Restore on resume.** Before a `resume` starts the engine (after the
  mount), a missing transcript is put back from the
  latest copy, created whole or not at all (a temporary file linked into
  place; never over a file that is there), and the tick warns that it was
  restored. A transcript that is gone with no copy, for a session whose
  events were read from one, fails the resume with that reason and
  unmounts: resuming would start the agent blank under its old id. A
  session that never wrote a transcript resumes as before.
- **The log.** No transcript content and no record of the copies: the
  archive is its own index, and the events already derived from the lines
  are in the log.
- **Not built.** The archive is host-local and is never pruned; moving it
  to R2 is the way off this host.

## Disk room

The host's disks are shared with other projects, so Spawn guards what it
writes (the gate's scratch in `TMPDIR`, workspaces and mirrors under the
workspace root, deploy dumps) so a full disk corrupts no
state and wedges nothing:

- **The gate refuses to start without room.** With less than
  `SPAWN_GATE_MIN_FREE_GB` (default 10) GiB free in `TMPDIR`, `gate.sh`
  exits 5 with a no-room fact before it makes any scratch
  (`scripts/disk.sh`). The integrator records it as `no_room`, which is
  never a verdict on the candidate and never counts toward a halt. If no
  room is left even for the fact, the integrator measures `TMPDIR` itself.
  It tries again with a backoff, and after 2 hours it tells the supervisor
  once (fleet-architecture.md §10.2, §10.3). The integrator passes the variable
  through. The gate's scratch is
  `$TMPDIR/spawn-gate.XXXXXX`, so cleanup can tell it from everyone else's.
  The integrator runs one gate at a time that uses the shared test server
  (`--gates`, more only with a test server per gate), and beside it the
  gates of missions marked `no-test-database`; each gate checks the floor
  at its own start. Measured
  2026-11-06, a Spawn gate's scratch peaks near 1.7 GiB, two at once
  3.4 GiB, well inside the default floor. Routine cleanup removes only scratch untouched for a day, which no
  running gate (its wall clock, `SPAWN_GATE_WALL_CLOCK_MINUTES`, 120 minutes by default, at most) is.
- **The loop watches free space.** Once a minute `spawn loop` reads the free
  space and capacity of the workspace root and `TMPDIR` (`statvfs(2)`).
  The configured warning threshold `SPAWN_DISK_WARN_GB` (default `20` GiB)
  and floor `SPAWN_DISK_FLOOR_GB` (default `2` GiB) apply in full on volumes
  `>= 100 GiB` (and when capacity is unknown), and cap proportionally on
  small volumes (`warn <= total / 5` with a `64 MiB` guarded minimum;
  `floor <= total / 10` with a `16 MiB` guarded minimum, never raising a `0`
  setting). A path that falls under its effective warning threshold is
  recorded once as a control record `host.disk {label, path, state: "low",
  free_bytes, warn_bytes, floor_bytes, total_bytes?}`, and once as
  `state: "recovered"` when it is back by the recovery hysteresis above
  that threshold (`1 GiB` on volumes `>= 20 GiB`, scaled to `5%` clamped to
  `1 B..=1 GiB` on smaller volumes so a small `tmpfs` can recover without
  flapping). The latest record per path is read back from the log on start,
  so a restart records nothing twice. A path the loop no longer watches
  (the workspace root or `TMPDIR` changed) is never read again, so a `low`
  record it left is closed by the loop at its first check with `state:
  "recovered", reason: "unwatched"` and the old record's numbers: its
  condition ends for every reader of the log, and it is not told as a
  recovery. A path's latest record reaches the supervisor's digest once: a
  `low` one ("disk space on this host") is a condition, kept in the
  dispatcher's plan (and the attention queue) as told and unresolved until
  the path's `recovered` record replaces it, however long that takes; a
  `recovered` one of the last day ("disk space back on this host") is
  news, resolved by being told. The fleet view's health carries `disk`:
  per path its free space now (read by `spawn serve`), the effective
  thresholds and its latest record, and the health strip shows it. A
  failure to read or record is a line in the loop's log, never a failed
  pass.
- **Under the floor no new execution starts.** While any of the paths was
  under its effective `SPAWN_DISK_FLOOR_GB` floor (default `2` GiB,
  proportionally scaled on volumes under `20 GiB`) at the latest reading,
  the dispatcher holds its `start` and `resume` orders (decided again every
  pass, so nothing is lost; the loop logs `dispatch: held N new
  execution(s)`) and residents are not revived. Running executions go on,
  and crash recovery (`recover`) also checks the same volume-scaled effective
  floor when classifying `disk_full` waits and probing for recovery; typed
  input, stops and digests still go, and the supervisor is still kept alive
  so someone can act.
- **Routine cleanup**, hourly, by `spawn-maintenance.timer`
  (`OnCalendar=hourly`, `RandomizedDelaySec=5min`, `Persistent=true`;
  `scripts/maintenance.sh`, [install](../deploy/systemd/README.md#disk-room)):
  the gate's scratch directories (exactly
  `spawn-gate.` plus six characters, a directory, owned by this user, whose
  gate is gone: a gate removes its own on exit, and records its pid, start
  time and boot in it, so one whose process no longer runs was left by a
  killed gate and one whose process runs stays, however old; a scratch
  without that record goes when not modified for a day, or for the gate's
  wall clock when that is longer; none goes while a process still has a
  file open in it); and deploy.sh's
  `spawn-YYYYMMDD-HHMMSS.dump` files in the backups directory beyond the
  newest 5. `pg-backup.sh` rotates its own `spawn-auto-*.dump`; every other
  file is left alone. A dry run (`SPAWN_MAINTENANCE_DRY_RUN=1`) prints what
  would go.

Not guarded: the kache compiler cache (`~/.cache/kache`, a derived cache
outside Spawn's cleanup), the mirrors under `<root>/.sources`, which hold
branches, and the transcript archive under `<root>/.transcripts`, which
holds the agents' history; none of them is pruned automatically.

<a id="systemic-auto-gc"></a>

### Systemic Auto-GC (`spawn gc` & `spawn-gc.timer`)

Complementary to `spawn-maintenance.timer` and CAS `spawn storage gc`, the
3-layer systemic auto-GC (plus the opt-in host scratch sweep, item 3) reconciles
transient runtime and release state safely
without touching immutable ledgers or active upgrades (`Part of #263`):

1. **PostgreSQL sweep (`public.spawn_gc_sweep(p_policy)` · owner-only)**:
   - Runs strictly under the schema owner role (`42501` for `spawn_reader`,
     `spawn_supervisor`, `spawn_human`, `spawn_node_gateway`) and acquires locks
     in the database lock order (`L0 -> L2 -> L3`). Defaults to `apply = false`
     (read-only dry-run). Because `spawn-loop` runs under `KillMode=process`,
     SQL GC never synthesizes `execution.ended`; `Bridge::end()` exclusively
     owns ending executions.
   - **Step A**: deletes stale `spawn_bridge_shards` rows whose session
     advisory lock (`1399957338`) is no longer granted in `pg_locks`, and
     reports live `active_bridges`.
   - **Step C**: transitions expired `spawn_agent_queue` `delivering` leases
     (`coalesce(claimed_at_ms, updated_at_ms) + lease_ms <= now`) via the
     shared helper `spawn_agent_queue_expire_leases` under deterministic
     per-session L3 advisory locks, setting `status = 'failed'`,
     `error = 'delivery_lease_expired'`, and appending the standard redacted
     `agent.queue_updated` (`action = 'lease_expired'`) ledger event.
   - **Step D**: bounded (`max_row_deletes`, default `10000`, range
     `1..=100000`) pruning of terminal rows only: `spawn_agent_queue`
     (`delivered`/`cancelled`/`failed`, default retention `14` days, `1h..=365d`)
     and `spawn_remote_jobs` (`completed`/`fallback_local`/`dead_letter`/`cancelled`,
     default retention `30` days, `1h..=365d`). Append-only/audit tables
     (`spawn_events`, `spawn_session_state`, `spawn_agent_sessions`, `mission_*`,
     `spawn_cost_*`, `prov_*`) are never deleted.
   - **Step E & audit**: invokes `spawn_node_sweep()` prior to per-session L3
     locks and records a single `host.gc` control event when `apply = true`.

2. **Host disk & release GC (`crates/spawn-cli/src/gc/` · `spawn gc`)**:
   - Dry-run by default; pass `--apply` (and `--json`, `--db-only`, or
     `--disk-only`) to apply.
   - Holds non-blocking `flock` on `<rsi-dir>/self-upgrade.lock` (default
     `$SPAWN_RSI_DIR` or `~/.local/share/spawn-rsi`) **only** during the
     sub-millisecond release metadata scan and atomic `rename` of doomed
     directories to sibling `.gc-trash-<pid>-<seq>-*` entries, then releases
     the lock before recursive `remove_dir_all`, DB GC, or artifact GC. Any
     concurrent `self-upgrade.sh` colliding during that narrow window fails
     closed with `flock -n` (`exit 1`) and can be retried; if a prior GC crash
     leaves `.gc-trash-*` over 1 hour old, subsequent runs sweep it outside
     the lock.
   - Mandatory retained set: `readlink current`, `readlink previous`,
     `upgrade-state.json` (`current_version`, `previous_version`,
     `target_version`), newest `--keep-releases` (default `3`, hard floor `2`)
     releases and matching `web-extracted/<tag>`, plus `pre-upgrade-*` backups
     within `14` days. Prunes legacy `web.prev` / `web.pre-symlink` only when both
     `web` and `previous` are valid directory symlinks and legacy entries are
     older than `7` days.
   - Orphan `node-artifacts/` & `node-results/` pruning (`--artifact-retention-days`,
     default `7`, min `1`) fails closed when database state is unavailable
     (`--disk-only` or DB error), preserves `registry-manifest.json`, active
     job directories (`queued`/`leased`/`result_pending`), and their referenced
     content digests, and pairs integrator cache/blob reuse mtime refreshes
     with a pre-delete `symlink_metadata` freshness re-stat and canonical
     parent verification (zero shell invocation, zero symlink traversal).

3. **Host scratch sweep (`crates/spawn-cli/src/gc/host/` · `spawn gc --host`, `--all`)**:
   - Opt-in: `--host` sweeps only the host's own scratch, `--all` runs the
     standard sweeps above and then it; dry-run unless `--apply`
     (`--dry-run` says so explicitly). The timer does not run it.
   - **L0 first (RAM)**: `spawn-*`/`.spawn-*` directories at the top of
     `--ram-root` (default `/dev/shm`, swept only when `/proc/self/mountinfo`
     shows it on `tmpfs`/`ramfs`; an explicit root that is not refuses the
     run), untouched for `--ram-ttl-minutes` (default `60`). Files there are
     never candidates (POSIX shared memory objects). Under memory pressure
     (`MemAvailable` under 10% of `MemTotal`) the biggest go first, and the
     whole RAM tier is reclaimed before any disk tree is walked.
   - **L1 (disk)**: at the top of each tmp root (`--tmp-root`, which must
     be in `/tmp`, `/var/tmp` or `TMPDIR`; default `TMPDIR` and `/tmp`)
     Spawn scratch directories and `spawn-*.log` runner logs, and
     PostgreSQL test clusters named `*-pg*` (a `PG_VERSION` or
     `.s.PGSQL.*` there or one below), untouched for `--tmp-ttl-hours`
     (default `24`); under `--worktree-root` (no default) the
     `target`/`target-*` build directories holding cargo's `CACHEDIR.TAG`
     of linked worktrees, untouched for `--target-ttl-days` (default `7`).
     A worktree's sources are never touched.
   - **Fail-closed**: each candidate stays for the first reason that holds,
     reported per item (`skip`: `symlink_refused`, `not_owned`,
     `outside_allowed_root`, `protected_main_checkout`, `holds_transcript`,
     `unreadable`, `active_cargo_process`, `live_postgres_postmaster`,
     `active_pid_lock`, `within_ttl`, `dry_run`): a symlink; another user's,
     or holding any entry another user owns; moved; on, in or
     around D6's stores (`spawn-d6*` by name under any root, any tree
     holding a `.d6` state directory, and `SPAWN_D6_TMPFS_ROOT` — its
     per-branch layers hold uncommitted work behind no lock) or a configured
     Spawn directory (`SPAWN_D6_CAS_DIR`, `SPAWN_WORKSPACE_ROOT`,
     `SPAWN_RSI_DIR`, `SPAWN_BACKUP_DIR`, `FLEET_PG`, `PGDATA`, the release
     directory); a mount point, holding one or another filesystem; a
     transcript (`*.jsonl`) inside; a directory inside that cannot be read or
     an entry that cannot be stated (each candidate is walked from
     descriptors, `openat`/`fstatat` with no symlink followed and never off
     its filesystem, and nothing unreadable is passed over); a held `flock`,
     a `*.pid` /
     `postmaster.pid` / socket lock naming a live (or unreadable) pid, a
     gate owner record (`.gate-owner`) of a running gate; on Linux a process
     working in it, holding a file in it open or mapped, a cargo-family
     process naming it or working in its checkout, a lock on a file in it
     (`/proc/locks`: POSIX `fcntl`, OFD and `flock` alike), or a Unix socket
     bound in it (on Linux a missing `/proc`, or one that does not show this
     process itself, `/proc/net/unix` or `/proc/locks`, keeps everything);
     an mtime within its TTL.
   - `--apply` removes from file descriptors: the parent and the entry are
     each checked by device and inode before anything is unlinked.
     Directories are emptied from their own descriptor (`openat` with
     `O_NOFOLLOW`, `fstatat` with `AT_SYMLINK_NOFOLLOW`, `unlinkat`): never
     following a symlink, refusing any entry on another filesystem
     (`st_dev`) or whose stated owner (`st_uid`) is not the user, stopping
     at a transcript or a `.d6` store. Each emptied directory, the
     candidate included, stays open while its name is opened again and
     checked by device and inode, and until `unlinkat(..., AT_REMOVEDIR)`
     (which removes only an empty directory) returns, so its inode number
     cannot be reused before that check.
   - The limit: neither POSIX nor Linux has an `unlinkat` that checks the
     inode it unlinks, so a rename between the last check and the unlink
     cannot be prevented from userspace alone. That window is open to
     whoever may rename entries in the parent directory: the user, root, or
     another user where the directory's permissions allow it. A sticky
     directory (`/tmp`, `/dev/shm`) narrows it to the entry's owner, the
     directory's owner and root, but only for entries directly inside it;
     a configured root (`--tmp-root`, `--ram-root`, `--worktree-root`) and
     the directories nested in a candidate need not be sticky. A file's
     unlink has the same window after its check.

4. **Bridge cross-host safety & systemd timer (`deploy/systemd/spawn-gc.{service,timer}`)**:
   - `Bridge::end()` ends an execution immediately when `Runner::Gone` and
     `!workspaces.is_mounted(&active.workspace)` (e.g. a leftover foreign-host
     workspace path), avoiding a 20-tick `execution.end_stalled` wait.
   - `spawn-gc.timer` runs `spawn gc --apply --json` every 15 minutes
     (`OnCalendar=*:0/15`, `RandomizedDelaySec=60s`, `Persistent=true`,
     `After=network-online.target spawn-loop.service`, `Nice=19`,
     `IOSchedulingClass=idle`, `MemoryMax=128M`) isolated from `spawn-serve`'s
     restricted roles.

### What uses the disk

Transcripts are never deleted (the owner's ruling), so the transcript
archive is the one steady grower, and what it grows by is the figure that
says when storage needs a decision. The page shows it, beside what else
uses the disk:

- **The loop's sample.** `spawn loop` records a control record
  `host.storage {archive_bytes, archive_files, projects_bytes,
  projects_files}` through `spawn_host_record` at its start, and then
  whenever its latest one is an hour old (`crates/spawn-cli/src/storage.rs`):
  the regular files, apparent sizes summed, under `<root>/.transcripts` and
  under Claude Code's projects directory as the Bridge resolves it
  (`SPAWN_CLAUDE_PROJECTS`, else `$CLAUDE_CONFIG_DIR/projects`, else
  `$HOME/.claude/projects`), and `database_bytes`, the live database's
  size (`pg_database_size`, as `health.storage.database` reads it;
  objective 085), left out of a sample whose database size cannot be read.
  A symbolic link is not followed; a directory
  that cannot be read is skipped. A sample that could not be written is
  tried again a minute later, and never fails a pass. The control fold
  takes the record into no table; the samples are read from the log
  (index `spawn_events_host_storage`).
- **`/api/fleet`'s `health.storage`.** `free_bytes` is the free space of the
  workspace root's file system, read at each request (`df`). The sizes are
  read at most every 10 minutes and kept between reads, with `read_at_ms`
  saying when: the page polls `/api/fleet` every 3 s in every tab, and one
  walk of the live root (about 35,000 entries) takes about 0.3 s. The
  figures:
  - `archive {path, bytes, files}`: `<root>/.transcripts`;
  - `projects {path, bytes, files, before}`: Claude Code's own transcripts;
    `before` is the `projects_files` of the newest sample at least an hour
    older than `read_at_ms` (null without one), so a loss of them (as on
    2026-11-12 00:34, when a test run removed every one on the host) shows
    as a fall;
  - `workspaces {path, bytes}`: the regular files under the root outside
    `.transcripts`, `.transcripts-progress`, `.caches`,
    `.spawn-workspace-backend`, and `test-schemas-seen.json` (plus
    `.partial`);
  - `workspace_breakdown` (`#105` / PR #184; see [`crates/spawn-cli/src/storage.rs`](../crates/spawn-cli/src/storage.rs),
    [`crates/spawn-cli/src/serve/storage.rs`](../crates/spawn-cli/src/serve/storage.rs), and [api.md](./api.md)):
    `{workspace_count, total_bytes, repo_bytes, git_bytes, build_cache_bytes,
    files, truncated, workspaces: [{name, total_bytes, repo_bytes, git_bytes,
    build_cache_bytes, files, truncated}]}`, scanning all non-`.` real
    directories under `root` without following symlinks, bounded globally by
    `200,000` directory entries, classifying `.git` (`git_bytes`), `12` build-cache
    directory names plus standard `CACHEDIR.TAG` directories (`O_NOFOLLOW |
    O_NONBLOCK`, `build_cache_bytes`), and remaining regular files
    (`repo_bytes`), and sorting inline `workspaces` descending by `total_bytes`
    (capped at top `32` while aggregates cover all `workspace_count`
    workspaces);
  - `shared_build_cache` (`#105` / PR #184): `{path, bytes, files, enabled}`
    when shared host build caches are enabled (`enabled: true`) or a residual
    real `<root>/.caches` directory exists on disk (`enabled: false`), else
    `null` (symlink-safe apparent regular-file bytes);
  - `database {name, bytes, schemas, log_bytes, tables}`:
    `pg_database_size`, its schemas other than `pg_*`,
    `information_schema` and `public`, its event log's bytes (the sum of
    `spawn_events.kind`'s `pg_column_size`: what the data justifies), and
    the five largest tables of the store's schema by
    `pg_total_relation_size`, `[{name, bytes}]`, largest first;
  - `test_databases [{role, name, bytes, schemas}]` (objective 074): the
    gates' test database (`SPAWN_TEST_DATABASE_URL`, role `test`) then the
    engines' (`SPAWN_FLEET_TEST_DATABASE_URL`, role `fleet_test`), each only
    when its URL is set; one that cannot be read has its name, bytes and
    schemas null and an `error`. The 2.7 GB of 2026-11 was the fleet's test
    database, 2533 schemas tests left, first misread as live-database bloat
    (the live one was 159 MB for a 35 MB log); the loop's `database_size`
    alert (docs/fleet-architecture.md, "Alerts") now says when any of them
    outgrows the live log;
    the Storage card shows a row for each ("Gate test database", "Fleet
    test database", note "<n> schemas") once one holds a schema or cannot
    be read, none while every one is a fresh database with no schema; the
    "Database" row's note says the log's size ("log <size>") from 0.1 MB;
  - `growth_bytes_per_day`: what was appended to the archive, its bytes
    now less the `archive_bytes` of the oldest sample of the last 7 days,
    over the days between them, rounded down; null without a sample at
    least a day old;
  - `growth_parts` (objective 085): `{archive, projects, database}`, the
    bytes a day of each grower that persists, each measured as the
    archive's: its size now less its size in the oldest sample of the last
    7 days that carries it (`archive_bytes`, `projects_bytes`,
    `database_bytes` against this answer's `database.bytes`), over the
    days between, rounded down; null without such a sample a day old. An
    older sample without `database_bytes` (from before 085) still counts
    for the other two. `archive` equals `growth_bytes_per_day`. Workspaces
    are left out: checkouts come and go with tasks. `session_backups`
    (objective 097) is the session backups' growth.
    /var/backups/spawn-sessions is root's (0700), and on btrfs each version
    is a reflink copy, so the tree's apparent size says nothing of the
    disk. The part is measured from the backups' status file instead,
    named by `SPAWN_SESSION_BACKUP_STATUS` (no default): its
    `estimated_bytes`, the sum of each kept version's `new_bytes`
    (deploy/session-backup.sh). It is measured as the others, against the
    oldest sample carrying `session_backup_bytes`. The loop's `host.storage`
    sample records that number as `session_backup_bytes`; a sample whose
    file does not read, or holds no such number, leaves it out and is
    still written;
  - `growth_from_parts` (objective 098): for every part of `growth_parts`,
    the moment it is first measured. That is the `at_ms` of the oldest
    sample of the last 7 days carrying its field, plus a day (083's rule,
    per part). It is null without such a sample, and the archive's is also
    null without a workspace root. The archive's equals `growth_from_ms`.
    The Storage card dates each grower's line from it ("measured from
    <local date and time>", `storageView`'s rows' `measured_from`) while
    that line's growth is null and the moment is after the sizes' read.
    The session backups have no line: while they are pending, 091's
    forecast date covers them;
  - `growth_excluded` (objective 097): the parts left out of the sum
    because their source cannot be read now: `["session_backups"]` while
    no status file reads, or the one that reads holds no
    `estimated_bytes` number. A format change excludes the part; it never
    nulls the whole forecast. It is `[]` otherwise. An excluded part is
    null and not counted;
  - `persistent_growth_bytes_per_day`: the counted parts' sum, null while
    any counted part is null (a counted part with no sample a day old is
    still null, and so is the sum);
  - `days_left`: `free_bytes` over `persistent_growth_bytes_per_day`,
    rounded down; null when it is null or not above zero.

  Without a workspace root, `archive`, `workspaces`, `workspace_breakdown`, `free_bytes` and the
  growth are null; `shared_build_cache` is populated only when an explicit
  `SPAWN_SHARED_BUILD_CACHE_DIR` is configured.
- **The Storage card.** Home's host section ("Every agent and the host")
  shows the four rows (web/src/resources.ts `storageView`): "Transcript
  archive" with "grows about <size> a day" (or "not measured yet"), "Claude
  Code transcripts" with "<files> files" (and ", down from <before>" when
  the count fell), "Workspaces", and "Database" with its largest table; and
  under them "about <days> days at the growth of the archive, Claude
  Code's transcripts, the database and the session backups" when the
  session backups are counted, "... Claude Code's transcripts and the
  database" when they are not (or from an older server), or "How long the
  disk lasts: not measured yet". While they are left out, a note under it
  says "session backups are not counted". On live,
  `SPAWN_SESSION_BACKUP_STATUS=/var/backups/spawn-sessions/status.json` is
  set in the loop's and serve's environment (a lead step). The part is
  null for a day after it is first set, and so are the sum and days left,
  as after 085's deploy. A size reads
  "<n> MB" to one decimal under 1024 MB (1 MB is 1024 * 1024 bytes), "<n>
  GB" from there.

## Alerts

What went wrong is recorded, not printed into a pane
([fleet-architecture.md](fleet-architecture.md) §3.4). Each alert transition
is a control record in the stream, in the same shape as everything else:

- `alert.fired {key, kind, subject, evidence, text, notice?}` — one
  occurrence. `key` names it (a task's state change, a halt's record, a
  crash line's stamp and pid, a reading's time, a backup's record, and so
  on); `evidence` holds the record's `event_id` or the reading's measure and
  threshold. A notice (`notice: true`) is news and never clears.
- `alert.cleared {key, kind, subject, evidence}` — what cleared it, with the
  clearing record's `event_id` (or the log line, or the reading).
- `alert.judged {key, verdict}` (objective 092) — the owner's judgement of an
  alert, `spawn alert judge <key> [<key>...] right|false|stale|duplicate`
  (several keys, the verdict last, each its own record; a refused key is
  said, the others are still judged, and the status is 1; issue #71): `right`
  (objective 148) a real need, the others one that should not have been
  raised. `right` changes nothing else: an open alert stays open (its
  condition clears it later, and it keeps its verdict) and a cleared one
  keeps its clearing. Any other verdict clears an open alert (its
  `cleared_evidence` `{judged: <verdict>}`); a cleared one keeps its
  clearing and gains the verdict. The writer refuses another verdict, a key
  no alert has, a notice and an alert judged already. The loop reads it at
  its next pass and, but for `right`, treats the alert as cleared: it
  retries no clear, and a later occurrence of the same kind and subject
  fires anew.

The records are written by the loop through `spawn_alert_record` (owner
only) and folded into `spawn_alerts`, one row per key: `key` (primary key),
`kind`, `subject`, `state` (`open`, `notice` or `cleared`), `notice`,
`text`, `evidence`, `fired_event_id`, `fired_at_ms`, and `cleared_event_id`,
`cleared_at_ms`, `cleared_evidence`, `verdict` and `judged_at_ms`.
`/api/alerts` adds each row's `outcome`: null while open and for a notice,
`cleared` when its condition cleared it, else its verdict. The fold — and the writer — refuses a
second `alert.fired` for a key, an `alert.cleared` without its `alert.fired`
and a second `alert.cleared`, so an alert fires once per occurrence and
clears at most once, across restarts and two loops at once. The loop reads
the keys back on start and fires nothing twice; `spawn alerts --once`,
`spawn alerts --follow` and `/api/alerts` read the table, so the fleet, the
supervisor and the dashboard see the same alerts (`spawn_reader` and the
supervisor's login may read it; only the owner writes it).

## Not built

- **Files over the cap**: they stay in the workspace only; nothing keeps
  them past an unmount.
- **Streams as segments**: transcripts and gate logs as compressed segments
  in R2, indexed by execution in PostgreSQL.
- **Backlog, scenarios and gate versioned with the source**.
- **PostgreSQL reachable from other hosts** through a Cloudflare Tunnel +
  Access.

## Where state lives

| State | Where | Rebuildable? |
| --- | --- | --- |
| Event log | PostgreSQL, one container on this host, bound to 127.0.0.1 | It *is* the source |
| Event log backups | `spawn backup dump`, every hour: an encrypted `pg_dump` in R2 bucket `spawn-store` under `postgres/hourly/` (6 h), plus the day's first under `postgres/daily/` (7 d) and the ISO week's first under `postgres/weekly/` (28 d), bucket-locked against deletion and expired by R2 lifecycle; a copy the plausibility check doubts goes to `postgres/suspect/` (30 d) ([deploy/backup](../deploy/backup/README.md)) | They are the copy; the key is kept off-host |
| What an engine did | read by the Bridge from transcript and pane into the log | Yes: in the log |
| Full transcript text | `~/.claude/projects/...` on the compute host, copied to `<root>/.transcripts/<agent>/` on each pass of the Bridge it grew and at execution ends; the last 14 days leave the host in the daily bundle below | From the archive, on the same host (restored before a resume when missing); from `bundles/` on another host |
| Code: mission sources | bare repos (`missions/*.git`) or remote URLs | Remote URLs: yes |
| Code: agents' work | immutable D6 Merkle snapshots in `<root>/.d6/cas` tracked by PostgreSQL `RefLedger` (`spawn_refs` + `refs.journal`), exported via `GitBorderAdapter` to host-local mirrors (`<root>/.sources/*.git`) and pushed as `spawn/<agent>` to a source that is a directory on this host (a remote source receives none) | Yes for missions with a directory source; no for remote sources, scratch missions and the default repository |
| Work a task lands | the source's `spawn/<agent>`, fetched by the integrator into its mirror's `refs/spawn-integrate/<agent>`; judged only when it contains the agent's latest checkpoint (its `artifact.committed` in the event log) | Yes: the source holds it; nothing on the host that ran the agent is needed |
| Large files in workspaces | content-addressed D6 CAS blobs in `<root>/.d6/cas` up to `SPAWN_MAX_FILE_MB` (default 100 MiB); files over `SPAWN_MAX_FILE_MB` stay on disk only unless already tracked on `main`; separately, `GitBorderAdapter` exports raw Git blobs up to the fixed 100 MiB `spawn_cas::GIT_POINTER_THRESHOLD` (`<= 100 MiB`) and `spawn-pointer-v1` pointers strictly above it (`> 100 MiB`), regardless of `SPAWN_MAX_FILE_MB` | Up to `SPAWN_MAX_FILE_MB`, as code; **no** over it |
| A mission's settings (gate, accept, budget, objectives) | `mission_missions`, the fold of its latest `mission.configured`, which holds the whole configuration: `spawn mission configure` merges what it is given into the row read under the append lock and records the result, clearing only on its `--no-<setting>` switches; clearing the gate, or moving accept away from gate, is refused while a task of the mission is `landing` (nothing would land it: GitHub issue #9) ([fleet-architecture.md](fleet-architecture.md) §10.3) | Yes: from the log |
| Backlog, scenarios, gate | files in the controller's checkout, by absolute path | **No** on another host (versioning them with the source is not built) |
| Secrets | `spawn.env`, `~/.config/spawn/*`, mode 600 | Deliberately not stored |

### What leaves the host

`spawn backup` (crates/spawn-cli/src/backup.rs) is the binary's part; the
timers, the bucket's lifecycle and lock rules and the README are the owner's
(deploy/backup). Each run records what it did, through the owner-only
`spawn_backup_record`:

- `backup.dumped {keys, tiers, skipped, sha256, bytes, stored_bytes, events,
  max_event_id, held_bytes, written_bytes, alert_bytes, limit_bytes,
  over_alert, suspect?, dump_ms, upload_ms}` — one `pg_dump -Fc` of the
  database `spawn backup` records into, its `spawn_events` rows and highest
  id counted in the archive itself, encrypted (AES256) and decrypted back to
  compare its sha256. A dump holding fewer events than the newest good one,
  or under half its size, is suspect and goes to `postgres/suspect/` only
  (exit 3). The tiers come from the earlier records: hourly always, daily
  the UTC day's first good dump, weekly the ISO week's first.
- `backup.bundled {kind, base_event_id, keys, tiers, skipped, sha256, bytes,
  stored_bytes, repos, missing, transcripts, held_bytes, written_bytes,
  alert_bytes, limit_bytes, over_alert, duration_ms}` — one encrypted tar
  holding `manifest.json`, a git bundle of every mission source's branches
  and tags (whole, or `--not` its base's heads; a source with none is
  recorded `empty`, an increment records its `delta` (added, moved, removed
  refs) and the `bundled` refs its bundle holds, and one that needs no bytes
  has no file) and the transcript archive's files of the last
  `SPAWN_BACKUP_TRANSCRIPT_DAYS` (14) days, whole or the bytes appended since
  its base's recorded sizes.
- `backup.verified {ok, reason, key, sha256, dumped_event_id, expected,
  events, max_event_id, database, server, bundle, duration_ms}` — the restore
  drill: the newest good dump fetched, decrypted, restored into a database of
  its own on `SPAWN_BACKUP_DRILL_DATABASE_URL` (never the source), its events
  and watermark compared with that record's (never with the live database),
  the database dropped, and the newest bundle fetched, unpacked and compared
  with its own record (`bundle`: `checked`, the key, kind, repos, verified
  alone, transcripts). Exit 0 both pass; 1 either does not; 2 cannot run.

Nothing is written past `SPAWN_BACKUP_R2_LIMIT_MB` (10,000,000,000 bytes,
the free tier in decimal GB): every run lists the whole bucket under
`<root>/.backup.lock` and skips any copy that would pass it, the hourly one
included (a dump whose hourly copy was skipped exits 4, so its timer unit
fails). `SPAWN_BACKUP_R2_ALERT_MB` (8,000,000,000) is the owner's alert: the
record says `over_alert` and the run says it on its output; objective 030's
`backup_budget` alert is raised from that record. The passphrase
(`SPAWN_BACKUP_KEY_FILE`) and the R2 credentials (`SPAWN_R2_ENV_FILE`) are
mode-600 files read by path and on stdin, never on a command line, in the
output or in a record. A host restored from these: the log from a dump, the
sources and the transcript window from the newest full bundle and the
increments after it.

## Where the one store runs

This host plus Cloudflare R2. PostgreSQL stays here and its backups go to an
R2 bucket (built). Other hosts are meant to reach PostgreSQL through a
Cloudflare Tunnel + Access (not built). The ways to reach one store, and their trade-offs:

| Option | What it takes | Trade-off |
| --- | --- | --- |
| Private network (Tailscale/WireGuard) to this host | install it on each host | no TLS work; this host stays the single point of failure |
| Managed PostgreSQL + S3-compatible bucket (e.g. Neon/Supabase + R2) | TLS client; move the data once | off-host durability and backups; a bill and a provider |
| Cloudflare Tunnel + Access in front of this host (the one chosen) | `cloudflared` on each client | reachable from anywhere without an open port |

## Core lines (objective 084)

`GET /api/core-lines` gives the four core lines the owner steers by
(performance, storage, observability, recoverability), each one north star
and its guardrails, every figure `{key, name, unit, value, range, state}`.
The storage line reads health.storage as `/api/fleet` does: the north star
`storage.days_left`, then `storage.free_bytes`, `storage.archive_growth`
(the archive's growth a day), `storage.database_ratio` (the live database's
bytes over its `log_bytes`), `storage.test_database_bytes` (the largest
readable test database) and `storage.test_database_schemas` (the most test
schemas). The performance line (objective 086) gives the pages' figures:
its north star `performance.report_to_live` (the Scorecard's fleet value
over its default 7 days; with a mission's live landing it carries
`by_mission`, each mission with one as `{mission, value, n,
live_at_landing}` by mission, `value` null below the Scorecard's minimum,
objective 159), then `performance.gate_time` (the gate time's
median), `performance.decided_nothing` (the gate time's `undecided_ms` over
its `total_ms`, a share; null when the total is 0), `performance.first_pass`
and `performance.usd_per_landing` (`/api/cost?window=7d`). A value the page
does not have is not collected. These are kept for a minute, so Home's
minute poll does not compute the 7-day windows again; the ranges file is
still read at every request.

The observability line has the north star `observability.needs_you_right`,
"Needs you is right" (objective 148): of the needs (alerts, never notices)
fired in the last 7 days (`fired_at_ms`, through `spawn_alerts_time`), the
share the owner judged `right` of those judged (`spawn alert judge`); no
value while fewer than 5 are judged. Beside its value the figure says
`judged: {fired, judged, unjudged}` (unjudged = fired − judged; none when
not read), and the card says it after the name ("Needs you is right (5
judged, 1 unjudged of 6)"). A need nobody judged counts neither way, and a
clearing is never evidence (A23: the former cleared ÷ ended counted a false
alert whose condition went away as right).

The storage line's last two guardrails (objective 094) are read only.
They come after the frame's five.

`storage.unowned_scratch_bytes`, "Scratch nobody owns" (bytes; null with
no roots), is the bytes of the scratch nobody owns. The Core lines file
names the roots: `"storage": {"scratch_roots": [<dir>], "scratch_exclude":
[<path>]}`. Each top-level entry of a root is one of three:
- owned: its `.spawn-owner` file, `<pid> <start ticks>` (the integrator's
  pid file's form), names a process still running at that start time; or,
  with no marker, something in it changed in the last 24 h;
- gone: its marker names a process that does not run, or a pid now used by
  another process;
- idle: no marker, and nothing in it changed in 24 h.

The figure is the gone and idle entries' file lengths. These are never
counted:
- symlinks, never followed at any depth (nor dated);
- an entry holding a `*.jsonl` file;
- `.transcripts`, and names starting `incident-` or ending `.pending` or
  `-pending`;
- `/data/recovery`, `/var/backups/spawn-sessions` and Claude Code's
  projects directory, and anything under them or holding them;
- the configured excludes.

So that a large root is collected within its bound (objective 155):
- a folder whose claim's lease runs (objective 140) is someone's and never
  walked whole: its build paths only, its `bytes` null in the answer. A
  claimed folder whose lease has ended is walked whole, "lease ended";
- an entry whose marker's process runs is never walked. An unmarked,
  unclaimed entry's walk stops at its first change in the last 24 h: it is
  its maker's. Gone and idle entries are walked whole;
- an unmarked, unclaimed directory holding a claim whose lease runs one
  level below is a session folder: it is no entry itself, and each of its
  children is judged as an entry of its own by the same rules, so one claim
  hides none of its unclaimed siblings. Finding one reads the claim files
  one level down only;
- a root inside another root (`/data/tmp/ccd` beside `/data/tmp`) is walked
  as its own: the outer root's walk skips an entry that is, or holds,
  another root, so nothing is counted twice. An exclude that is a root is
  for the roots around it, not its own walk; an exclude that holds a root
  refuses that root ("exclude <X> hides root <Y>: a root under an exclude
  is never read"), named in the answer and serve's log, and the figure is
  not collected while it stands.

`"scratch_bound": {"entries": <n>, "ms": <n>}` in `storage` sets each
root's bound (both whole numbers from 1; otherwise the default, a million
entries and 5 s).

The answer lists `scratch` `{roots, unowned: [{path, bytes, reason:
"gone"|"idle"|"lease ended"}]}`, the 20 largest first.

`storage.leaked_test_schemas`, "Leaked test schemas" (count; null when no
test server answered), is the sum over the test servers of the schemas
(not `public`, not the system's) left over by a test that is gone. All
three must hold:
- no live session's `application_name` is its name;
- the `<pid>` of `spawn_test_<pid>_…` is no process on this host (a name
  with no pid has no owner);
- it was made at least 24 h ago, by its comment `{"made_at_ms": <ms>}`.
  Without a comment that reads so, it is dated by its first sight. The
  first sights are kept in `<workspace root>/test-schemas-seen.json`,
  `{"<server>/<schema>": <ms>}`: a schema is added when first seen, a first
  sight never moves, and a schema gone from a server that answered is
  dropped.

Every test schema is made so (`PostgresStore::connect_in_schema_with_options`,
`TestSchema`, the spawn-postgres test helpers, `made_schema_sql`). Its
connection's `application_name` is the schema's name, and it carries that
comment.

The test servers are read in this order:
- `SPAWN_TEST_DATABASE_URL` ("test") and `SPAWN_FLEET_TEST_DATABASE_URL`
  ("fleet_test");
- each `storage.test_database_url_files` entry `{name, url_file}`.

A URL file is used only when this user owns it as a regular file at mode
0600, and its URL names a local socket or a loopback host. It must also
not name the live database: that is compared by the database each URL
names (local or not, port, database name, after libpq's defaults), so
another spelling of it is refused too. A refused file is listed in
`ignored_ranges` as `storage.test_database_url_files.<name>` with why. No
URL is printed.

Each server is read by one statement over `pg_namespace` and
`pg_stat_activity` (`spawn_postgres::test_schemas`), on a connection of
its own, 5 s connecting and 5 s querying. A server that does not answer is
left out, and serve's log says why. The answer lists `test_schemas`
`[{server, schemas, leaked}]`.

Both are read on a thread of their own, at most every 10 minutes and kept
between. A request, and the loop's sample, gets the kept reading and never
waits; only the first read after start is waited for, at most 10 s, and
until it ends the figures are not collected. A scratch walk is bounded to
5 s and a million entries per root, or `scratch_bound`. One past its bound keeps the previous
figure and says so in serve's log; it never gives a partial count.

Nothing here removes, moves, renames or touches a file or a schema. A
sweep is the owner's decision.

The live file (a lead step):
- `scratch_roots` `["/var/tmp/spawn", "/data/tmp", "/data/tmp/ccd"]` and
  `scratch_exclude` `["/var/tmp/spawn/sync", "/data/tmp/ccd"]` (objective
  155: each `/data/tmp/ccd` session folder an entry with its owner and
  age);
- ranges: scratch nobody owns max 2147483648 (2 GB), leaked test schemas
  max 200;
- on live the schema figure reads 0 for the first day, since no schema has
  been seen 24 h before.

The recoverability line (objective 087) has the north star
`recoverability.restores_passed` (objective 093, below) and four guardrails: `recoverability.cloud_dump_age` and
`recoverability.cloud_bundle_age` (ms since the newest `backup.dumped` and
`backup.bundled`, the records health.backups names on `/api/fleet`),
`recoverability.nightly_age` (ms since the oldest `judged_at` among the
nightly's fact files, every non-hidden `*.json` in `<workspace
root>/nightly`; the scenario logs, lock and run files beside them are not
facts, and a fact with no `judged_at` or that cannot be read is passed
over) and `recoverability.nightly_red` (the facts whose `red_since` is set,
as the integrator holds a source's landings). Each is null without its
record or files. The card shows ages as spans ("32 min", "30 h"). The live
ranges: copy max 7200000 (2 h), bundle max 93600000 (26 h), nightly age max
93600000, nightly red max 0.

The north star (objective 093) counts the critical resources whose
restore drill passed in the last 7 days. Which resources count is the
recovery table's (sync/recovery.md), so the rows live in the Core lines
file beside the ranges, read at every request:
`"recoverability": {"drills": [{"name", "record"?: <type>, "unit"?:
<name>.service}], "session_backup_status"?: <path>}`. A row with `record`
passed at the newest control record of that type with `ok` true (the
database drill's `backup.verified`). A row with `unit` is read without root
through `$SPAWN_SYSTEMCTL show -p Result,ExecMainStatus,ExecMainExitTimestamp
--timestamp=unix -- <unit>` (`SPAWN_SYSTEMCTL` defaults to `systemctl`),
run as argv with no shell, each call bounded to 3 s (one that runs over is
killed and is no pass) and its duration in serve's log, a reading kept for
60 s: it passed when `Result` is `success` and `ExecMainStatus` 0, at its
exit timestamp. A unit name other than `[A-Za-z0-9][A-Za-z0-9@._-]*.service`
is never run and serve's log names it as refused: a leading `-` is an
option to systemctl (`-H<host>` is an SSH connection to that host, and the
file is writable by the agents' account), and a `.timer` has no `ExecMain*`
result. A row with neither has no drill. The figures:
`recoverability.restores_passed` (count, the rows whose last pass is within
7 days; null with no rows), then, after 087's guardrails and only when the
file names `recoverability` (without it both would be null),
`recoverability.session_backup_age` (ms since the status file's `at`, epoch
seconds; null without one) and `recoverability.oldest_drill_age` (ms since
the oldest of the rows' last passes, rows that never passed left out; null
with none). The answer lists `drills`, `[{name, source ("record <type>",
"unit <name>" or null), passed_at_ms}]` in the file's order, and the Home
card lists them under the recoverability row with their last pass, "never
passed" or "no drill". The live file (a lead step, from recovery.md): the
database (record `backup.verified`), the session files (unit
`spawn-session-backup-drill.service`), the other rows as the table says,
configuration and credentials with no drill; `session_backup_status`
`/var/backups/spawn-sessions/status.json`; ranges: restores passed min 6,
session backup max 1800000 (30 min), oldest drill max 604800000 (7 days).

Ranges live only in one file, `SPAWN_CORE_LINES_FILE`, by default
`<workspace root>/core-lines.json`, shaped `{"ranges": {<figure key>:
{"min"?: number, "max"?: number}}}`, read at every request: an edit shows
without a restart. A figure's `state` is `in` (within its range, bounds
included), `out`, `no_range` or `not_collected`. An entry naming no figure,
or with no number min or max, is listed in `ignored_ranges`; a missing file
is no ranges, and a broken one gives a `ranges_error`. Home's "Core lines"
card shows each line, colours a guardrail out of range, and says a broken
file and the ignored entries. Nothing but `spawn serve` reads the file.

The owner's interventions through the queue (objective 156): the ranges
file may name the queue, `{"observability": {"queue_file": <absolute
path>, "queue_utc_offset_minutes": <minutes east of UTC>}}` (the offset 0
when absent or beyond 14 h). Then `/api/interventions`, and so Home's
figure and Core lines' `observability.interventions_per_agent_hour`, count
each `## lead-mac <H:MM or HH:MM> <text>` heading of that file in the
window as one intervention, `source: "queue"`: kind `owner_decision` when
the text holds the word "owner" in any case, else `steering`; `by_kind`
then always says both. Nobody else's heading counts (the lead relays what
lead-mac posted; a reviewer's post is no intervention), nor a heading with
no time. qpost's headings carry no date, so a heading's day is read back
from the end of the file, in the queue's local time: the newest is on the
local date of now, or the day before when its time is more than 5 minutes
later than now's; each earlier heading more than 12 h later than the one
after it is a day before it, otherwise the same day (headings minutes out
of order are no midnight); more than 24 h with no post breaks the reading.
An item's line is the text with control characters dropped, cut at 120
characters then "…". The file is read whole up to 4 MiB, beyond that its
last 4 MiB from the first whole line, and read again only when its length
or modification time changes. A relative path, no `queue_file` or no
ranges file: nothing is read and the answer is as before. The Fleet
strip's `health.human_per_agent_hour` and the scorecard's autonomy do not
count the posts yet (follow-up 158).

### Trends (objective 090)

The loop records a `host.core_lines` sample, `{"type": "host.core_lines",
"values": {<figure key>: <value>}}`, holding every figure of the answer
that has a value, at its start and then every
`SPAWN_CORE_LINES_SAMPLE_SECS` (default 3600). The reading runs on a thread
of its own (the dashboard's read-only connection and its statement
timeout), so it never holds a pass; one that has not come back in 5
minutes is given up. A sample that cannot be read or written is a line in
the loop's log and is tried again a minute later. `spawn_host_record`
refuses a sample whose `values` is not an object, and folds it into no
table; the samples have their own partial index,
`spawn_events_host_core_lines` (on `recorded_at_ms`). Every figure of
`GET /api/core-lines` carries `trend`: one `{day, value}` for each UTC day
of the last 7 (today and the 6 before) with a sample carrying it, that
day's last such sample, oldest first; empty without one. The card draws
each figure's points as a small line beside it, the change from the first
point to the last ("up 20%", "down 25%", "steady") as its title. No gate,
integrator or deploy step reads the samples or the trends.
