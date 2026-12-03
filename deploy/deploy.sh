#!/usr/bin/env bash
# Deploy the checked-out commit to the live fleet on this host.
#
#   deploy/deploy.sh <verdict-file>                  # build, install, move missions main, restart
#   deploy/deploy.sh --landed <outcome-file>         # build, install, restart: main already moved
#   deploy/deploy.sh --main                          # the same for the missions main a gate accepted
#   deploy/deploy.sh --check-phase2-cutover [<dir>]  # read-only Phase 2 go-uds preflight (zero host changes)
#
# SPAWN_DEPLOY_EDGE_MODE=legacy (default) | go-uds (opt-in Phase 2 split UDS+Go
# front cutover: spawn-core.service + spawn-node-{edge,gw,out}.service). Any
# other value is refused fail-closed. In legacy mode, any running Phase 2 units
# (the edge with its .path watcher, spawn-core with its socket) are stopped
# before restarting legacy units to prevent :8787/:18096 conflicts. Neither
# mode changes what starts at boot (deploy/systemd/README.md).
#
# The live system runs only what a deploy installed: the binary and UI in
# $live, and the controller ($live/controllers/spawn, deploy/controller.sh),
# the deployed commit's tree, from which the integrator runs the gate, its
# scenarios and the objective backlog, and the maintenance timer its script.
# Nothing live reads the owner's checkout: an owner edit (to gate.sh, a
# scenario, an objective in rsi/backlog) is live only after its deploy.
#
# <verdict-file> is what the gate wrote for this exact HEAD, judged against the
# missions repo's current main. Make it from the checkout being deployed:
#
#   main=$(git --git-dir="$HOME/.local/share/spawn-rsi/missions/spawn.git" rev-parse main)
#   git fetch -q "$HOME/.local/share/spawn-rsi/missions/spawn.git" main
#   SPAWN_GATE_VERDICT=$PWD/verdict.json sh scripts/rsi/gate.sh \
#     "$(git rev-parse --absolute-git-dir)" "$main" HEAD <the RSI mission's scenarios dir>
#
# The deploy refuses unless the verdict is "accepted", its "candidate" is HEAD
# and its "base" is the missions main it replaces. Without that, anything
# that could add a commit to this checkout (on a host without containers,
# every agent runs as the owner's uid) would be built, installed and pushed to
# main ungated, and `spawn mission moved` would make it look gated. The
# verdict file is only as trustworthy as the gate run that wrote it: a
# same-uid process could forge one too, so run the gate yourself, read its
# output, and keep this checkout where agents cannot write.
#
# --landed <outcome-file>: HEAD already landed on the missions main by the
# owner's gated push (`spawn mission push --gated --wait`, whose output is the
# file; design-owner-push-between-gates.md): the integrator judged it between
# gates and moved main itself. The deploy refuses unless the outcome is
# applied, a `source.moved` with verdict accepted, on this missions repo, to
# HEAD, and the missions main is still HEAD; it then pushes nothing and
# records no move (the integrator's source.moved did), and builds, installs
# and restarts as below. The file is trusted as a verdict file is: written by
# the owner's own `spawn mission push`, in a checkout agents cannot write.
#
# --main: HEAD is the missions main, and the store says a gate accepted it
# there (deploy-on-landing, #54: deploy/on-landing.sh runs it). No file is
# read: `spawn mission landing` reads the newest gate-accepted landing of
# exactly that commit on this missions repo from the control records, a
# `task.landed` of a task of a mission on it (the integrator writes one only
# after the task's gate accepted it) or a `source.moved` there with verdict
# accepted (an owner's gated push). The deploy refuses unless HEAD is main
# and such a landing names it; it then pushes nothing and records no move,
# as --landed. Those records are the integrator's and the owner's, written
# through owner-only functions; an agent writes none of them.
#
# How it ended. Once it holds the deploy lock, every deploy records how it
# ended, one `deploy.finished` (`spawn mission deployed`): `ok` true once it
# is live and every relay restarted, false with the reason it said (its last
# error, every URL in it replaced by <url>: the record is read by anyone who
# reads alerts, and nothing else of the deploy's environment goes in it),
# `by` landing for --main and owner for the others. A failure raises the
# `deploy_failed` alert, and the next deploy that succeeds clears it. A
# deploy refused by the lock records nothing: another deploy is running,
# which records its own. Nor does one refused for its spawn.env
# (check_env_file): the record is written with spawn.env's database URL, and
# a shell reading a bad line there could print its name. A record that
# cannot be written (a binary from
# before this, a database down) is said on stderr, never the deploy's
# failure.
#
# Steps, each one stops the deploy on failure:
#   1. no other deploy runs (flock on $live/deploy.lock), and there is room:
#      $TMPDIR and the target directory each have at least
#      SPAWN_DEPLOY_MIN_FREE_GB (default 10) free;
#   2. a deploy left pending by a deploy that died after its push (see 6) is
#      completed, with the integrator stopped (at once, never drained: below,
#      "Draining");
#   3. the verdict is accepted for HEAD over the current missions main, the
#      tree is clean, HEAD descends from that main (a deploy never drops
#      landed work), and HEAD tracks nothing under a node_modules/ (the UI
#      build runs the tools there);
#   4. a pg_dump of the live database into the backups directory (the
#      password reaches pg_dump through PGPASSWORD, never argv);
#   5. HEAD is exported (`git archive`, so nothing untracked or ignored in
#      the checkout is built) to $TMPDIR/spawn-deploy-export-<uid>, with the
#      checkout's web/node_modules linked in; a release build without the
#      compiler cache into the persistent SPAWN_DEPLOY_TARGET (default
#      ~/.cache/spawn/deploy-target) and the UI build (only
#      web/vite.config.ts, named with --config; postcss configured inline)
#      run there, both in the bubblewrap sandbox of scripts/sandbox.sh (no
#      network, $HOME hidden, writable only the export and the target
#      directory): proc-macros and the UI's build tools run the candidate's
#      code, not the owner's. The binaries and UI are staged in $live
#      (spawn.staged, spawn-hc.staged, spawn-node-gateway.staged, web.staged),
#      not installed. Only after the release build has produced
#      $target/release/spawn-gate (checked to be a regular executable) is
#      the controller for HEAD built beside the current one
#      ($live/controllers/spawn-<head>, its web/node_modules a reflink copy
#      of the checkout's, which must be installed from HEAD's lockfile),
#      passing that gate binary as controller.sh's optional fifth argument
#      so the revision switched to in step 6 carries bin/spawn-gate and
#      gate.sh resolves it first; the export and anything still staged are
#      removed on every exit;
#   6. the integrator is stopped, its gates left running in their units
#      (below, "Gates outlive the integrator"), or drained and stopped
#      (below, "Draining") when its binary runs them as children, main is
#      read again (it must still be the
#      verdict's base), the staged binary migrates the schema, no landing
#      is left split across the D6 binding (below, "The landing cutover"),
#      and only then binaries and UI are installed: the replaced copies
#      become spawn.prev,
#      spawn-hc.prev, spawn-node-gateway.prev and web.prev, unless the live
#      copy already is this build (a deploy run again keeps its rollback
#      copies; a first install of spawn-hc or the node gateway writes no
#      .prev), and the controller switches to
#      HEAD's (one atomic rename; the one it replaces stays as
#      controllers/spawn.prev, older ones are removed unless a process
#      still uses them). Then $live/deploy.pending is written
#      ("<main it replaces> <head>"), main moves forward (never forced),
#      every gated mission whose baseline was the old main takes the new one
#      (so the deploy is not mistaken for a push outside the gate), and
#      deploy.pending is removed;
#   7. every systemd user unit this host installed is made the same as the
#      deployed controller's deploy/systemd (deploy/sync-units.sh --apply:
#      changed files installed, one daemon-reload, a changed timer or path
#      unit try-restarted; a unit not installed is named, never installed;
#      a host-local unit or drop-in is left alone, and named when
#      deploy/systemd/host-local does not list it). Before this step no
#      deploy installed a unit, so a unit's change on main never went live
#      (spawn-maintenance kept a scratch age main had removed, issue #98).
#      A unit that cannot be written fails the deploy, live at HEAD, with
#      the services restarted;
#   8. the services restart; the base cache is warmed for the new main in
#      the background (see warm_base_cache); then each relay whose script
#      or unit changed gets it and a try-restart, and so does the node
#      gateway (spawn-node-gateway) when its binary or unit changed; a relay
#      or gateway unit that is not installed is skipped, any other failure
#      to restart one is reported after the deploy is live;
#   9. with SPAWN_DEPLOY_MIRROR set, the deployed main is published to the
#      mirror (below, "The mirror"): the one step that never stops the
#      deploy, or fails it.
# Any failure after the integrator stopped completes a pending deploy (when
# main is its head) and restarts the services before the deploy exits (with
# whatever binary is installed by then: the previous one, unless the failure
# came after the install). A deploy killed outright leaves deploy.pending;
# the next deploy completes it, or stops and says so when main is neither
# the main it replaced nor its head.
#
# The owner's hold. Before the owner gate, deploy/hold.sh holds landings on
# the missions repo (`spawn mission hold`), so no task lands while the gate
# judges against a fixed main and the verdict's base stays the live main;
# spawn-integrate keeps running (every gate, every other source, objective
# assignment). Once it holds the deploy lock, this script releases the hold
# it owns (`spawn mission release --expect-hold <id>` on a CAS-capable
# binary, the exact id hold_landings recorded or renewed) on every exit path:
# after a success, once main moved forward and `spawn mission moved`
# recorded it (the tasks that waited land at the next pass, judged again on
# the new main), and after any failure (after a pending deploy is completed
# and the services restarted). A CAS mismatch means a newer hold replaced
# ours; that newer hold is logged and left intact. A release with no hold
# records nothing, and a release that fails is said, never the deploy's
# failure. hold_landings fails closed if `spawn mission list` fails or its
# `.holds` is not an array, and Case 1 acquires with `--if-unheld` so a hold
# won in the race is not stolen; a manual operator hold is never released.
# The pending-completion path calls hold_landings twice in one process; the
# second call recognizes the hold this deploy already owns and renews its
# exact id atomically. A deploy refused by the lock leaves the hold to the
# deploy that holds the lock, and so does one refused for its
# SPAWN_DEPLOY_DRAIN_SECS (capped at 85800) or SPAWN_DEPLOY_MIRROR_SECS:
# those checks come before the lock, so the hold may be a running deploy's,
# and the refusal says the hold stays. So does one refused for its spawn.env
# (check_env_file): that check runs once the lock is held but before the
# exit handler is set, so nothing is released, and the refusal says the hold
# stays. A hold left by
# a deploy killed outright expires on its own (SPAWN_SOURCE_HOLD_SECS, 3 h by
# default).
#
# The landing cutover (#363). A binary from #363 on moves a source's main
# only to a candidate D6's main can follow, through an acceptance bound to
# the D6 project its gate judged (the verdict's `project`), and records a
# landing only once D6's main is there. An acceptance recorded without its
# `project` (by a binary from before) is judged again before anything is
# pushed: nothing to do here. Except for a landing the running binary
# pushed and was stopped before it recorded: its candidate is on its
# source's main already, and the new binary would never record it (its D6
# advance takes only a bound acceptance). So, with the integrator stopped
# and the schema migrated, the deploy stops before the install while any
# task is `landing` under an acceptance without its `project` whose
# candidate is its source's main (or under it, for a source that is a
# local repository): the services restart on the running binary, which
# records that landing at its next pass, and the next deploy goes through.
# A source whose main cannot be read stops the deploy the same way:
# unchecked is not checked. A held source's tasks were never pushed, and
# stop nothing.
#
# Gates outlive the integrator (gate v2 step 2). The running integrator
# records its gate mode atomically at startup in
# <SPAWN_GATE_ENV_FILE>.mode as "<MainPID> units" or "<MainPID> children"
# (0600; spawn-cli gate::write_gate_mode). The deploy decides the stop mode
# ONCE from that record with a strict read order (units_mode_pid): ONE
# `systemctl --user show -p MainPID --value spawn-integrate`, the value must
# be a positive decimal, THEN the marker file's exact content must be
# "<that pid> units", and only THEN `systemctl --user is-active --quiet
# spawn-integrate` must succeed. Only that exact record means the gates run in
# systemd user units of their own (spawn-gate-*), so the main deploy takes
# `units` mode: its hold need is effective_units_stop_secs + 600, where the
# effective window is max(SPAWN_DEPLOY_DRAIN_SECS,
# SPAWN_INTEGRATE_DRAIN_SECS+60, the unit's TimeoutStopUSec ceiling) and a
# need above 86400 is refused naming every input (R6-2) instead of being
# silently clamped; the stop itself is a PLAIN
# `systemctl --user stop spawn-integrate` — never stop_unit_now and never a
# SIGKILL-by-name. R6-4 truth from crates/spawn-cli/src/integrate.rs
# term_drains: the SIGTERM-as-drain handler is registered only when
# SPAWN_INTEGRATE_TERM=drain AND the gates are the integrator's own children
# (!units) AND the mode is Loop; in `units` mode that handler is NOT
# registered, so SIGTERM is the default action and ends the integrator at
# once (it does not run a TERM drain). KillMode=mixed signals the main
# process alone; the spawn-gate-* units are separate units outside the
# integrator's cgroup and survive the stop; the integrator that starts after
# it adopts each running gate and records it once. The hold sizing is the
# conservative bound for the synchronous plain stop plus the
# migration/install/restart tail. The pending-completion path is
# different: it calls hold_landings/stop_integrator with `now`, which stops
# at once via the SIGKILL-first path (a gate landing on the pending head
# would move main past it). A missing/non-numeric MainPID, a "children"
# record, a stale pid, an unreadable marker or an inactive unit fails CLOSED
# to draining; the installed binary's strings are never used as a mode
# fallback. The strict decision is re-verified immediately before the stop
# with the SAME one-query order: if the MainPID, marker or active state
# changed in between, stop_integrator refuses (stopped stays 0 and NO
# systemctl stop/kill is issued) and says so, naming the recorded and the
# now-observed pid. The controller a running judging's gate came from is
# kept until that judging is gone (deploy/controller.sh). What follows is for
# a children-mode integrator: the deploy that installs it drains the one
# before, as before.
#
# Draining. Stopping the integrator used to kill every gate it ran, which
# then started again from nothing (24 gates, 9.7 gate-hours in the 72 h to
# 2026-11-09 19:00, every one of them a deploy's restart). When the installed
# binary can drain (objective 037: its `spawn integrate` usage names
# --drain; read from the binary, nothing is run to ask), and the integrator
# is running, the deploy runs `spawn integrate --drain` first: the
# integrator starts no gate, lets the running ones record their verdicts and
# exits 0. The deploy waits at most SPAWN_DEPLOY_DRAIN_SECS (default 3600,
# a whole number from 1 to 85800: drain plus the 600 s landing-hold margin
# must fit the Rust hold's 86400 s cap with no clipping; refused before
# anything else otherwise), then stops the unit at once either way: it
# restarts an integrator that
# exited after RestartSec (10 s), and a stop in that wait cancels it. That
# stop never drains again: in children mode spawn-integrate.service's
# SPAWN_INTEGRATE_TERM=drain makes a SIGTERM a drain request (the integrator
# registers the SIGTERM-as-drain handler only when term_drains holds:
# drain && !units && Loop), so on the drain and `now` paths the deploy sends
# SIGKILL to the integrator's main process first, and the drain's bound is
# the deploy's whole wait (stop_unit_now). The strict `units` decision never
# reaches this block: stop_integrator's units branch re-verifies the record
# and issues only a plain `systemctl --user stop` (in units mode SIGTERM ends
# the integrator at once rather than draining; the hold is sized
# effective_units_stop_secs + 600, no SIGKILL-by-name; see
# "Gates outlive the integrator"). A
# drain past the bound stops the gates still running, as a stop always did,
# and is said, not a failure; a binary that cannot drain, or a drain that
# fails, gets the plain stop, and the deploy says what it costs. Landings
# are held first (hold_landings: the owner's hold, under the integrator's
# landing lock, released on every exit path; deploy/hold.sh's, when
# active, is kept), so no Spawn task lands during the drain; one that does
# all the same moves main, and the deploy then stops (step 6).
# Every other source's gates drain too; while draining, no new gate starts
# anywhere, so the bound is also how long the fleet's queue waits.
# The integrator bounds its drain itself (SPAWN_INTEGRATE_DRAIN_SECS, read
# from the same spawn.env, 7200 when unset): at that bound it stops the gates
# still running, unjudged, and still exits 0. When that bound is below the
# deploy's (or is no bound the integrator accepts), a drain that ends proves
# nothing about the gates: the deploy warns before it waits and does not say
# every gate recorded its verdict. A deploy that finds a pending deploy
# (step 2) does not drain for it: it holds landings, then stops the
# integrator at once (SIGKILL to its main process, never a drain: a gate
# landing on the pending deploy's head would move main past it, and
# complete_pending would then stop: "main is elsewhere"), and says what it
# costs. A deploy killed outright leaves the integrator stopped, so there
# is rarely a gate to lose there.
#
# The mirror. With SPAWN_DEPLOY_MIRROR set (a URL, or a remote of the
# missions repo; in the environment or in $live/spawn.env, the environment's
# value first, and an empty one there means no mirror for that deploy), a
# deploy that succeeded publishes the main it deployed: `git push
# --no-follow-tags <mirror> <head>:refs/heads/main` from the missions repo,
# a plain push, never forced, so the mirror's main only ever moves forward,
# and main alone: no tag goes with it, whatever push.followTags says. It is
# the last thing
# a deploy does: on exit, after the services restarted and the owner's hold
# was released, so it delays neither (the deploy lock is held until it
# ends), and only when the deploy exits 0. A deploy that failed publishes
# nothing, nor does one that is live with a relay not restarted; the next
# deploy's push carries their commits too. A mirror whose main HEAD does not
# contain (someone pushed there) refuses the push, and the deploy names both
# commits; that, a mirror out of reach, a push without a credential, and a
# push not done within SPAWN_DEPLOY_MIRROR_SECS (default 60, a whole number
# from 1 to 60, refused before anything else otherwise) are one line on
# stderr each, never the deploy's failure: its exit status stays 0. The
# deploy holds no credential and names no URL of its own: the push
# authenticates as any `git push` of this user does (an ssh key, a
# credential helper), and never asks for one (GIT_TERMINAL_PROMPT=0, no
# stdin). Unset: nothing is published, and nothing is said.
# The credential never goes in the URL: git hands a URL to its helpers as an
# argument (`git push`, `git remote-https`), where every process on the host
# reads it from /proc for as long as the push runs. So a mirror that carries
# one is refused, before the backup and before any service is touched,
# without the URL being printed or given to any command: an http(s) URL with
# any user part (a token is often the user alone), any other URL with a
# user:password (ssh://git@host/... and git@host:... stay), and a remote, or
# a URL after git's url.<base>.insteadOf and pushInsteadOf, that resolves to
# such a URL. Put the credential in a credential helper (`gh auth
# setup-git`) or use a deploy key over ssh. Unlike a push that fails, this
# refusal is the deploy's (as a bad SPAWN_DEPLOY_MIRROR_SECS is): an empty
# SPAWN_DEPLOY_MIRROR in the environment deploys without the mirror.
#
# Rolling back. spawn.prev is the previous binary. Once the deployed binary
# has written an event kind the previous one does not know (EventKind is a
# closed enum: docs/upgrading.md, "Version-coupled boundaries"), the previous
# binary fails to decode the log and halts on it, so swapping spawn.prev back
# is safe only before any such event exists. After that, roll forward with a
# fix instead.
set -euo pipefail

PROG=deploy
live=${SPAWN_LIVE:-$HOME/.local/share/spawn-rsi}
missions=$live/missions/spawn.git
pending=$live/deploy.pending
target=${SPAWN_DEPLOY_TARGET:-${XDG_CACHE_HOME:-$HOME/.cache}/spawn/deploy-target}
min_free_gb=${SPAWN_DEPLOY_MIN_FREE_GB:-10}
drain_secs=${SPAWN_DEPLOY_DRAIN_SECS:-3600}
mirror_secs=${SPAWN_DEPLOY_MIRROR_SECS:-60}
# R2 P1-2A/P1-2C: hold ownership for hold_landings/release_hold.
# deploy_hold_id is the hold this deploy itself acquired (Case 1) or renewed
# (Case 2); release_owner_gate_hold marks a pre-existing deploy/hold.sh
# "owner gate ..." hold whose release this deploy owns; hold_landings_ran
# lets release_hold's early-exit fallback inspect once instead of releasing
# blindly. A manual operator hold (any other reason) never sets these.
deploy_hold_id=""
release_owner_gate_hold=0
hold_landings_ran=0
# R3 P1-2/P1-3: the exact hold id this deploy must release. CAS releases
# pass --expect-hold so a newer hold that replaced ours is never touched;
# early_id/early_reason carry the one hold inspected on the pre-trap path.
early_id=""
early_reason=""
# R3 P1-4/P1-5: the stop mode is decided ONCE in hold_landings from the
# running integrator's PID-stamped mode record, and stop_integrator consumes
# the decision instead of re-probing (a mode change between the two is a
# refusal, never a silent drain/kill). deploy_stop_mode is now|units|drain;
# deploy_stop_units_pid is the MainPID the units record named at decision
# time.
deploy_stop_mode=""
deploy_stop_units_pid=""
edge_mode_env=${SPAWN_DEPLOY_EDGE_MODE+set}
edge_mode=${SPAWN_DEPLOY_EDGE_MODE:-legacy}
core_sock_timeout_secs=${SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS:-15}
repo=$(git rev-parse --show-toplevel)
cd "$repo"
# shellcheck source=deploy/backup/lib.sh
. "$repo/deploy/backup/lib.sh"
# shellcheck source=scripts/sandbox.sh
. "$repo/scripts/sandbox.sh"
# shellcheck source=deploy/detach.sh
. "$repo/deploy/detach.sh"

say() { printf 'deploy: %s\n' "$*"; }

# validate_edge_mode: Fail-Closed mode check for SPAWN_DEPLOY_EDGE_MODE and
# SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS, in both modes: a cutover waits that
# long for each Phase 2 front to serve, a rollback for each legacy one.
validate_edge_mode() {
  case $edge_mode in
  legacy | go-uds) ;;
  *)
    die "SPAWN_DEPLOY_EDGE_MODE must be 'legacy' or 'go-uds', not '$edge_mode'; nothing was done, and an owner's hold on $missions stays held (deploy again, or: spawn mission release --source $missions)"
    ;;
  esac
  [[ $core_sock_timeout_secs =~ ^[1-9][0-9]*$ ]] && [ "${#core_sock_timeout_secs}" -le 3 ] && [ "$core_sock_timeout_secs" -le 300 ] ||
    die "SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS must be a whole number of seconds from 1 to 300, not '$core_sock_timeout_secs'"
}

# node_edge_env_path: host environment file read optionally by spawn-node-edge.service.
node_edge_env_path() {
  printf '%s' "${SPAWN_NODE_EDGE_ENV:-$HOME/.config/spawn/node-edge.env}"
}

# file_mode_octal <path>: GNU or BSD octal permissions (e.g. 600), empty if missing.
file_mode_octal() {
  stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1" 2>/dev/null || true
}

# nearest_existing_path <path>: walk upward until an existing path or root/dot.
nearest_existing_path() {
  local dir=$1
  while [ ! -e "$dir" ] && [ "$dir" != / ] && [ "$dir" != . ]; do
    dir=$(dirname "$dir")
  done
  printf '%s' "$dir"
}

# checked_env_python <--check|--get|--dump|--exec|--db-exec> ...: the ONE
# ASCII-only `python3 -I` engine shared by every spawn.env helper (R14,
# closing the Mac24 Codex CR R13 seven P1s + two P2s permanently; the engine
# itself was introduced in R13). Every file-reading mode opens the file on a
# single FD with os.O_RDONLY | os.O_NONBLOCK and requires
# stat.S_ISREG(os.fstat(fd).st_mode) on that exact fd before reading, so a
# swapped-in FIFO never blocks and directories/sockets/devices fail closed.
# Bytes are capped at 1 MiB and rejected on NUL, invalid UTF-8 or a non-LF
# split boundary that Python's splitlines() would honor but `while IFS=
# read -r` does not. Line classification is one validate_line() used by
# --check/--dump/--exec: exact legacy file:line:why messages (never a byte
# of the line), Unicode-aware unquoted-whitespace rejection via
# str.isspace() (U+2003 EM SPACE included), trailing-CR/export-prefix/
# malformed-quote/metacharacter bans. --dump/--exec share
# resolve_deploy_pairs(): every line is grammar-validated, but ONLY the R14
# positive allowlist (^SPAWN_[A-Z0-9_]+$ except SPAWN_CONTROLLER_PIN_PID,
# plus PGPASSFILE/PGPORT/PGUSER/PGDATABASE) is emitted/applied; the
# Rust-parity credential resolution (load_credential_secret mirrors
# crates/spawn-cli/src/config.rs:61-85, including the nested CR strip)
# resolves SPAWN_DATABASE_URL exactly once and CREDENTIALS_DIRECTORY never
# crosses the boundary. Modes:
#   --check <file>                 -> stdout "no <f>" / "<f> is not a
#                                     regular file" / "<f> cannot be
#                                     validated (<guard>)" / "<f>:<n>:
#                                     <why>"; rc1 on any refusal, rc0 ok.
#   --get <file> <key>             -> "found\0<v>\0END\0" rc0 /
#                                     "absent\0\0END\0" rc0 /
#                                     "missing\0\0END\0" rc3 / no output
#                                     rc1 for any other guard failure.
#   --dump <file>                  -> count\0 + allowlisted key/value pairs
#                                     + END\0; credential ok overrides
#                                     SPAWN_DATABASE_URL with the secret;
#                                     rc1 when resolution fails.
#   --exec <file> -- <cmd...>      -> scrub EVERY inherited PG* name plus
#                                     SPAWN_DATABASE_URL/DATABASE_URL/
#                                     CREDENTIALS_DIRECTORY, apply the
#                                     resolved allowlist pairs, execvpe.
#   --db-exec -- <cmd...>          -> take SPAWN_DATABASE_URL from the
#                                     startup-resolved environment only,
#                                     parse a postgres URI or strict
#                                     libpq key=value conninfo, strip the
#                                     password into PGPASSWORD, append
#                                     -w -d <clean URL>, set
#                                     PGCONNECT_TIMEOUT=10, execvpe.
checked_env_python() {
  python3 -I - "$@" <<'PY'
import os
import re
import stat
import sys
import urllib.parse

MAX_ENV_BYTES = 1024 * 1024
CREDENTIAL_NAME = "spawn.database-url"
CREDENTIAL_MAX_BYTES = 65536

# R14 positive allowlist for --dump/--exec (Mac24 Codex CR R13 P1-1): only
# SPAWN_<UPPER_DIGIT_UNDERSCORE> names (except the deploy-private
# SPAWN_CONTROLLER_PIN_PID) and the exact four libpq default keys read by
# crates/spawn-cli/src/config.rs::libpq_defaults (PGPASSFILE/PGPORT/PGUSER/
# PGDATABASE) may cross the validated-file boundary into the loader stream or
# the --exec child environment. Every other syntactically valid key is still
# fully line-validated (a malformed line still fails the whole gate) but is
# NEVER emitted or exported: POSIXLY_CORRECT, BASH_ARGV0/BASH_XTRACEFD/BASH_*,
# PATH, LD_*, verdict_file, _lce_*, SECONDS, UID, PGHOST/PGHOSTADDR/
# PGPASSWORD/PGOPTIONS/PGSERVICE, ANTHROPIC_API_KEY, RUST_LOG, foo, ...
SPAWN_KEY_RE = re.compile(r"^SPAWN_[A-Z0-9_]+$")
SPAWN_CONTROLLER_PIN_KEY = "SPAWN_CONTROLLER_PIN_PID"
ALLOWED_PG_KEYS = frozenset(("PGPASSFILE", "PGPORT", "PGUSER", "PGDATABASE"))

# Inherited DB/credential names dropped for --exec before applying the
# resolved pairs. The PG layer is broader: every inherited name starting with
# "PG" (PGHOST, PGHOSTADDR, PGPORT, PGUSER, PGDATABASE, PGPASSWORD,
# PGPASSFILE, PGOPTIONS, PGSERVICE, PGSSLMODE, PGCONNECT_TIMEOUT, ...) is
# scrubbed, so a caller's PGHOSTADDR/PGSERVICE/PGPASSWORD can never ride in;
# only the four allowlisted PG keys from spawn.env are re-applied.
SCRUB_DB_KEYS = (
    "SPAWN_DATABASE_URL", "DATABASE_URL", "CREDENTIALS_DIRECTORY",
)

FORBIDDEN_UNQUOTED_CHARS = "$`;&|()<>\"'\\~"
# `while IFS= read -r` splits lines on LF only; str.splitlines() also honors
# VT, FF, 0x1c-0x1e, U+0085 and the Unicode separators below, which would
# otherwise split one physical line into two accepted assignments. CR is not
# in this set: a trailing CR is classified per line with the exact CRLF why.
SPLIT_BOUNDARY_CHARS = "\v\f\x1c\x1d\x1e\x85\u2028\u2029"

# Exact why strings shared with the bash-era matrix in
# deploy/test-deploy.sh (the nine bad lines around its PG suite). They name
# file/line/reason only; no line byte is ever emitted.
WHY_CR = ("the line ends in a carriage return (CRLF): systemd's "
          "EnvironmentFile drops it, a shell keeps it in the value; save "
          "the file with LF line ends")
WHY_COMMENT_BS = ("a # comment that ends in a backslash: systemd's "
                  "EnvironmentFile continues it onto the next line, a shell "
                  "does not")
WHY_EXPORT = ("a line that begins with 'export ': systemd's EnvironmentFile "
              "does not read it as an assignment, so the units would not get "
              "the variable a shell sets; write it as NAME=value")
WHY_NAME = ("not NAME=value, a # comment or a blank line, so systemd's "
            "EnvironmentFile and this deploy's shell may read it differently")
WHY_SQ = ("a value that opens a single quote but is not one '...' with no ' "
          "inside")
WHY_DQ = ('a value that opens a double quote but is not one "..." with no $, '
          'backquote, " or backslash inside')
WHY_UNQUOTED = ("an unquoted value with whitespace or one of $ backquote ; "
                "& | ( ) < > \" ' backslash ~, which a shell reads otherwise "
                "than systemd's EnvironmentFile; quote the value with '...'")


def read_env_text(path):
    """Open path once nonblockingly and guard the exact fd.

    Returns (text, err); err is None on success or one of 'missing',
    'not_regular', 'unreadable', 'too_large', 'nul', 'utf8', 'boundary'.
    """
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK)
    except FileNotFoundError:
        return None, "missing"
    except OSError:
        return None, "unreadable"
    data = b""
    try:
        try:
            if not stat.S_ISREG(os.fstat(fd).st_mode):
                return None, "not_regular"
        except OSError:
            return None, "unreadable"
        while True:
            try:
                chunk = os.read(fd, 65536)
            except OSError:
                return None, "unreadable"
            if not chunk:
                break
            data += chunk
            if len(data) > MAX_ENV_BYTES:
                return None, "too_large"
    finally:
        os.close(fd)
    if b"\x00" in data:
        return None, "nul"
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        return None, "utf8"
    if any(ch in text for ch in SPLIT_BOUNDARY_CHARS):
        return None, "boundary"
    return text, None


def validate_line(line):
    """Classify one LF-delimited line exactly like the legacy bash gate.

    Returns ("skip", None) for blank/comment lines, (key, decoded_value) for
    an accepted assignment, or ("error", why). Line numbering is the caller's
    enumerate over text.split("\\n"), which matches `while IFS= read -r`.
    """
    if line.endswith("\r"):
        return "error", WHY_CR
    if re.match(r"^[ \t\v\f]*$", line):
        return "skip", None
    if re.match(r"^[ \t\v\f]*#", line):
        if line.endswith("\\"):
            return "error", WHY_COMMENT_BS
        return "skip", None
    if re.match(r"^[ \t\v\f]*export[ \t\v\f]", line):
        return "error", WHY_EXPORT
    match = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)=(.*)$", line)
    if not match:
        return "error", WHY_NAME
    key, value = match.group(1), match.group(2)
    if value == "":
        return key, ""
    single = re.fullmatch(r"'([^']*)'", value)
    if single is not None:
        return key, single.group(1)
    if value.startswith("'"):
        return "error", WHY_SQ
    double = re.fullmatch(r'"([^"$`\\]*)"', value)
    if double is not None:
        return key, double.group(1)
    if value.startswith('"'):
        return "error", WHY_DQ
    # Unicode-aware: str.isspace() catches U+2003 EM SPACE and friends
    # deterministically regardless of the shell locale (R13 P2-2).
    if any(ch.isspace() for ch in value):
        return "error", WHY_UNQUOTED
    if any(ch in FORBIDDEN_UNQUOTED_CHARS for ch in value):
        return "error", WHY_UNQUOTED
    return key, value


def parse_pairs(text):
    pairs = []
    for number, line in enumerate(text.split("\n"), start=1):
        kind, payload = validate_line(line)
        if kind == "error":
            return None, (number, payload)
        if kind == "skip":
            continue
        pairs.append((kind, payload))
    return pairs, None


def key_allowed(key):
    """R14 positive allowlist membership for a parsed env-file key."""
    if key == SPAWN_CONTROLLER_PIN_KEY:
        return False
    return bool(SPAWN_KEY_RE.match(key)) or key in ALLOWED_PG_KEYS


def resolve_deploy_pairs(pairs):
    """The ONE resolution shared by --dump and --exec (R14 P1-1/P1-4/P1-5).

    Every pair has already passed validate_line (whole-file grammar gate).
    Returns the allowlisted ``(key, value)`` list with the database URL
    resolved exactly once from the file's last CREDENTIALS_DIRECTORY:

      * credential load status "err" (symlink/mode/size/encoding/control
        bytes) -> None: the caller exits 1, never falling back;
      * status "ok" -> SPAWN_DATABASE_URL is set to the credential secret
        (config.rs database_url_secret preference), replacing any file URL;
      * status "none" -> the file's last SPAWN_DATABASE_URL is the source.

    R15 P1-2: the SAME non-blank gate (`db_source.strip()`) is applied to
    the WINNING source in BOTH branches, so a whitespace-only credential
    secret (`"   \n"`, `"\t \n"`, ...) — which load_credential_secret's
    Rust-parity empty/control checks accept as a non-empty UTF-8 string —
    fails resolution exactly like a blank file URL, in both --dump (the
    startup load latches spawn_env_failed and never sets spawn_env_loaded)
    and --exec (the child is never launched), matching --db-exec's own
    whitespace URL rejection.

    CREDENTIALS_DIRECTORY itself never matches the allowlist, so it is never
    emitted in the dump stream and never applied to the --exec child env;
    the child therefore cannot re-resolve a swapped credential directory and
    every DB consumer (pg_dump/psql/init-db/mission) uses the one
    startup-resolved URL even if the credential file is swapped mid-build.
    """
    cred_dir = None
    db_url = None
    for key, value in pairs:
        if key == "CREDENTIALS_DIRECTORY":
            cred_dir = value
        elif key == "SPAWN_DATABASE_URL":
            db_url = value
    cred_status, secret = load_credential_secret(cred_dir)
    if cred_status == "err":
        return None
    # R15 P1-2: one resolution expression and one non-blank gate for the
    # winning source (credential secret when present, else the file URL).
    db_source = secret if cred_status == "ok" else db_url
    if db_source is None or not db_source.strip():
        return None
    resolved = []
    db_emitted = False
    for key, value in pairs:
        if not key_allowed(key):
            continue
        if key == "SPAWN_DATABASE_URL":
            resolved.append((key, db_source))
            db_emitted = True
        else:
            resolved.append((key, value))
    if not db_emitted:
        resolved.append(("SPAWN_DATABASE_URL", db_source))
    return resolved


def load_credential_secret(cred_dir):
    """Mirror crates/spawn-cli/src/config.rs:26-85 (load_credential_secret).

    No .strip() on cred_dir itself: an empty/unset directory means "none".
    Returns ("none", None) when the credential file is absent, ("err", None)
    for any unsafe/unreadable/malformed credential, or ("ok", secret).
    """
    if not cred_dir:
        return "none", None
    cred_path = os.path.join(cred_dir, CREDENTIAL_NAME)
    flags = os.O_RDONLY | os.O_NONBLOCK | getattr(os, "O_NOFOLLOW", 0)
    try:
        cfd = os.open(cred_path, flags)
    except FileNotFoundError:
        return "none", None
    except OSError:
        # ELOOP (symlink with O_NOFOLLOW), EACCES, ENOTDIR, ... all fail closed.
        return "err", None
    try:
        try:
            cst = os.fstat(cfd)
        except OSError:
            return "err", None
        if not stat.S_ISREG(cst.st_mode):
            return "err", None
        if (cst.st_mode & 0o077) != 0:
            return "err", None
        size = cst.st_size
        if not (0 < size <= CREDENTIAL_MAX_BYTES):
            return "err", None
        chunks = []
        total = 0
        while True:
            try:
                chunk = os.read(cfd, 65536)
            except OSError:
                return "err", None
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
            if total > CREDENTIAL_MAX_BYTES:
                return "err", None
        raw = b"".join(chunks)
    finally:
        os.close(cfd)
    try:
        secret = raw.decode("utf-8")
    except UnicodeDecodeError:
        return "err", None
    # Mirror config.rs:71-75 exactly: strip at most one trailing '\n', and
    # only inside that branch strip one trailing '\r'. A bare trailing CR
    # (secret ending in '\r' with no LF) is therefore retained and rejected by
    # the control-byte check below (R14 P2-1).
    if secret.endswith("\n"):
        secret = secret[:-1]
        if secret.endswith("\r"):
            secret = secret[:-1]
    if secret == "" or "\n" in secret or "\r" in secret or "\x00" in secret:
        return "err", None
    return "ok", secret


def emit_dump(pairs):
    out = sys.stdout.buffer
    out.write(str(len(pairs)).encode("ascii") + b"\0")
    for key, value in pairs:
        out.write(key.encode("utf-8") + b"\0")
        out.write(value.encode("utf-8") + b"\0")
    out.write(b"END\0")
    out.flush()


def mode_check(path):
    text, err = read_env_text(path)
    if err == "missing":
        sys.stdout.write("no " + path + "\n")
        return 1
    if err == "not_regular":
        sys.stdout.write(path + " is not a regular file\n")
        return 1
    if err is not None:
        # unreadable/too_large/nul/utf8/boundary: name only the guard class,
        # never any byte of the file content.
        sys.stdout.write(path + " cannot be validated (" + err + ")\n")
        return 1
    pairs, bad = parse_pairs(text)
    if bad is not None:
        number, why = bad
        sys.stdout.write("%s:%d: %s\n" % (path, number, why))
        return 1
    return 0


def mode_get(path, key):
    """Single-key lenient reader with the R14 three-token protocol (P1-3).

    Success (key found, even to an empty value):
        b"found\\0<value>\\0END\\0"            exit 0
    File readable but the key absent:
        b"absent\\0\\0END\\0"                   exit 0
    Path does not exist:
        b"missing\\0\\0END\\0"                  exit 3
    Any other guard/parse failure (FIFO/dir/unreadable/too_large/nul/utf8/
    boundary): NO output at all                    exit 1
    The bash reader distinguishes the three states by token + wait status and
    fails closed on rc 1 or a malformed stream.
    """
    text, err = read_env_text(path)
    out = sys.stdout.buffer
    if err == "missing":
        out.write(b"missing\0\0END\0")
        out.flush()
        return 3
    if err is not None:
        return 1
    found = False
    value = ""
    # Lenient single-key semantics (the historical bash reader): one trailing
    # CR removed, leading whitespace stripped, blank/`#` skipped, optional
    # `export[ \t]+` removed, exact `<key>=` prefix, matching outer quotes
    # unwrapped when len >= 2, last match wins. Interior CR survives.
    for line in text.split("\n"):
        if line.endswith("\r"):
            line = line[:-1]
        line = line.lstrip(" \t\v\f\r")
        if line == "" or line.startswith("#"):
            continue
        export_match = re.match(r"^export[ \t]+(.*)$", line)
        if export_match is not None:
            line = export_match.group(1).lstrip(" \t\v\f\r")
        if line.startswith(key + "="):
            value = line[len(key) + 1:]
            if len(value) >= 2:
                if value.startswith('"') and value.endswith('"'):
                    value = value[1:-1]
                elif value.startswith("'") and value.endswith("'"):
                    value = value[1:-1]
            found = True
    if found:
        out.write(b"found\0" + value.encode("utf-8") + b"\0END\0")
    else:
        out.write(b"absent\0\0END\0")
    out.flush()
    return 0


def mode_dump(path):
    text, err = read_env_text(path)
    if err is not None:
        return 1
    pairs, bad = parse_pairs(text)
    if bad is not None:
        return 1
    # Shared resolver: positive allowlist + one credential/URL resolution.
    # A syntactically valid file whose DB source cannot be resolved fails.
    resolved = resolve_deploy_pairs(pairs)
    if resolved is None:
        return 1
    emit_dump(resolved)
    return 0


def mode_exec(path, rest):
    if len(rest) < 2 or rest[0] != "--":
        return 2
    cmd = rest[1:]
    if not cmd:
        return 127
    text, err = read_env_text(path)
    if err is not None:
        return 1
    pairs, bad = parse_pairs(text)
    if bad is not None:
        return 1
    resolved = resolve_deploy_pairs(pairs)
    if resolved is None:
        return 1
    env = dict(os.environ)
    # R14 P1-6 second layer: scrub EVERY inherited PG* name (including
    # PGHOSTADDR/PGSERVICE/PGOPTIONS/PGPASSWORD/PGCONNECT_TIMEOUT) plus the
    # three DB/credential names, then apply only the resolved allowlist
    # pairs. CREDENTIALS_DIRECTORY is not among them, so the child never
    # sees it and cannot re-resolve a swapped credential directory.
    for key in list(env.keys()):
        if key.startswith("PG") or key in SCRUB_DB_KEYS:
            env.pop(key, None)
    for key, value in resolved:
        env[key] = value
    try:
        os.execvpe(cmd[0], cmd, env)
    except OSError:
        return 127
    return 127


def _pg_unquote_bytes(raw):
    """Percent-decode one URI component to its EXACT raw bytes (R15 P1-3, R16 P1-2, R17 P2-2).

    The URI arrives here as a ``str`` decoded from the POSIX environment by
    Python's filesystem encoding, and that decoding differs by locale:

    * Under a Latin-1 / ISO-8859-1 / ISO-8859-15 filesystem encoding the raw
      UTF-8 bytes ``c3 a9`` (lowercase e-acute, U+00E9) are decoded one
      byte-at-a-time into two Latin-1 code points (``U+00C3 U+00A9``);
      feeding that ``str`` straight to ``unquote_to_bytes`` would UTF-8
      re-encode it into the double-encoded ``c3 83 c2 a9``.
    * Under ``LC_ALL=C`` Python can instead run in UTF-8 mode (this can
      happen even with ``PYTHONCOERCECLOCALE=0``), in which case ``c3 a9``
      decodes as UTF-8 directly; with UTF-8 mode disabled the codec is ASCII
      with ``surrogateescape``, so each non-ASCII byte is preserved as a
      lone surrogate (``c3`` -> ``U+DCC3``, ``a9`` -> ``U+DCA9``) rather
      than decoded as a Latin-1 code point.
    * Under a UTF-8 locale the bytes decode as UTF-8 normally.

    Calling ``os.fsencode(...)`` BEFORE
    ``urllib.parse.unquote_to_bytes(...)`` reverses the filesystem decoding
    uniformly in all three cases -- UTF-8, ASCII/``surrogateescape`` and
    Latin-1/ISO-8859-1 -- and recovers the exact original POSIX env bytes.
    ``unquote_to_bytes`` then maps every ``%xx`` escape straight to the byte
    ``0xx`` without a UTF-8 decode/re-encode round trip, so a non-UTF-8
    password such as ``%ff%80`` survives as ``b"\\xff\\x80"`` instead of
    becoming the U+FFFD replacement character (which a later ``.encode()``
    would turn into the three bytes ``ef bf bd``). Valid UTF-8 escapes (e.g.
    ``%c3%a9``) decode to the same UTF-8 bytes. ``+`` is deliberately NOT
    form-decoded: libpq keeps it a literal ``+`` in userinfo/query. A decoded
    NUL byte rejects the component (None).
    """
    dec = urllib.parse.unquote_to_bytes(os.fsencode(raw))
    if b"\x00" in dec:
        return None
    return dec


def parse_db_uri(url):
    """Parse a postgres(ql):// URI into (clean_url, pg_pass_bytes).

    Contract (Mac24 CR R13 P1-7, R15 P1-3 byte preservation): no `#`
    fragment split and no unquote_plus; authority is everything up to the
    first `/` or `?`; the userinfo password is split on the FIRST `:` and
    percent-decoded to EXACT bytes via `_pg_unquote_bytes`
    (`unquote_to_bytes`, so `%ff` stays `b"\\xff"` with no U+FFFD
    replacement); the authority is rebuilt from the raw user name +
    hostport (the password is gone); query segments are split on `&` then
    the first `=`, keys are percent-decoded to bytes for the password
    comparison only; exact `b"password"` captures the byte-unquoted value
    and is omitted; a case-variant password key (`Password`, `PASSWORD`,
    `%50assword`, ...) fails closed; every other segment is kept verbatim;
    an empty rebuilt query is dropped. The query password overrides the
    userinfo password (libpq precedence). The returned password is
    `bytes | None` so `mode_db_exec` can place it in `os.environb`
    untouched. Returns None for any malformed/NUL input.
    """
    match = re.match(r"^(postgres(?:ql)?://)(.*)$", url, re.DOTALL)
    if match is None:
        return None
    scheme = match.group(1)
    rest = match.group(2)
    cut = len(rest)
    for i, ch in enumerate(rest):
        if ch == "/" or ch == "?":
            cut = i
            break
    authority = rest[:cut]
    tail = rest[cut:]
    path = ""
    query = ""
    if tail:
        if tail[0] == "/":
            qpos = tail.find("?")
            if qpos < 0:
                path = tail
            else:
                path = tail[:qpos]
                query = tail[qpos + 1:]
        else:  # tail[0] == "?"
            query = tail[1:]
    if "\x00" in authority or "\x00" in path or "\x00" in query:
        return None
    userinfo_pass = None
    authority_clean = authority
    if "@" in authority:
        userinfo, hostport = authority.rsplit("@", 1)
        if ":" in userinfo:
            user, raw_pass = userinfo.split(":", 1)
            decoded_pass = _pg_unquote_bytes(raw_pass)
            if decoded_pass is None:
                return None
            userinfo_pass = decoded_pass
        else:
            user = userinfo
        authority_clean = (user + "@" + hostport) if user else hostport
    query_pass = None
    kept_segments = []
    if query:
        for segment in query.split("&"):
            if "=" in segment:
                k_raw, v_raw = segment.split("=", 1)
                # R16 P1-2: recover the exact POSIX key bytes via fsencode
                # before percent-decoding, mirroring _pg_unquote_bytes so a
                # non-UTF-8 locale cannot double-encode a literal key byte.
                k_bytes = urllib.parse.unquote_to_bytes(os.fsencode(k_raw))
                if b"\x00" in k_bytes:
                    return None
                if k_bytes == b"password":
                    decoded_pass = _pg_unquote_bytes(v_raw)
                    if decoded_pass is None:
                        return None
                    query_pass = decoded_pass
                    continue
                if k_bytes.lower() == b"password":
                    return None
            kept_segments.append(segment)
    query_clean = "&".join(kept_segments)
    pg_pass = query_pass if query_pass is not None else userinfo_pass
    clean_url = scheme + authority_clean + path
    if query_clean:
        clean_url += "?" + query_clean
    return clean_url, pg_pass


def parse_db_conninfo(text):
    """Strict libpq key=value conninfo parser for the non-URI branch.

    ASCII whitespace (` `, `\\t`, `\\n`, `\\r`, `\\v`, `\\f`) separates
    pairs; each pair is `keyword = value` with optional whitespace around
    `=`; a single-quoted value honors `\\\\` and `\\'` (a backslash before
    any other byte copies that byte); an unquoted value runs to whitespace
    and a backslash escapes the next byte. Fails closed on an empty keyword,
    a missing `=`, an unterminated quote, a trailing backslash, a NUL, or
    zero pairs. The exact `password` pair is captured (NUL rejected) and
    omitted from the reconstructed clean conninfo; any case-variant
    password keyword fails closed. Every surviving value is re-quoted with
    proper libpq escaping so the appended `-d` argument is a safe clean
    conninfo. Returns (clean_conninfo, pg_pass_bytes) or None: the captured
    password str is encoded with `os.fsencode` (surrogateescape round-trips
    raw non-UTF-8 environment bytes) so both parsers hand `mode_db_exec` a
    `bytes | None` for the `os.environb` PGPASSWORD.
    """
    ws = " \t\r\n\v\f"
    n = len(text)
    i = 0

    def skip_ws(pos):
        while pos < n and text[pos] in ws:
            pos += 1
        return pos

    pairs = []
    i = skip_ws(i)
    while i < n:
        kstart = i
        while i < n and text[i] not in "=" and text[i] not in ws:
            i += 1
        keyword = text[kstart:i]
        if keyword == "":
            return None
        i = skip_ws(i)
        if i >= n or text[i] != "=":
            return None
        i += 1
        i = skip_ws(i)
        if i < n and text[i] == "'":
            i += 1
            buf = []
            closed = False
            while i < n:
                ch = text[i]
                if ch == "\\":
                    if i + 1 >= n:
                        return None
                    buf.append(text[i + 1])
                    i += 2
                elif ch == "'":
                    closed = True
                    i += 1
                    break
                else:
                    buf.append(ch)
                    i += 1
            if not closed:
                return None
            value = "".join(buf)
        else:
            buf = []
            while i < n and text[i] not in ws:
                ch = text[i]
                if ch == "\\":
                    if i + 1 >= n:
                        return None
                    buf.append(text[i + 1])
                    i += 2
                else:
                    buf.append(ch)
                    i += 1
            value = "".join(buf)
        if "\x00" in keyword or "\x00" in value:
            return None
        pairs.append((keyword, value))
        i = skip_ws(i)
    if not pairs:
        return None
    pg_pass = None
    clean_pairs = []
    for keyword, value in pairs:
        if keyword == "password":
            pg_pass = value
            continue
        if keyword.lower() == "password":
            return None
        clean_pairs.append((keyword, value))
    parts = []
    for keyword, value in clean_pairs:
        quoted = "'" + value.replace("\\", "\\\\").replace("'", "\\'") + "'"
        parts.append(keyword + "=" + quoted)
    # R15 P1-3: return the password as raw bytes so mode_db_exec can set
    # PGPASSWORD in os.environb without a UTF-8 round trip.
    pg_pass_bytes = os.fsencode(pg_pass) if pg_pass is not None else None
    return " ".join(parts), pg_pass_bytes


def mode_db_exec(cmd):
    """--db-exec -- <cmd...>: run a DB client with the password out of argv.

    The URL/conninfo comes ONLY from the startup-resolved SPAWN_DATABASE_URL
    environment (the bash startup scrub + load already established it from
    spawn.env/credential). Empty/whitespace/NUL input, an unparseable target
    or a clean result that is empty or starts with `-` all exit 1. The
    password is handed to the child via PGPASSWORD as RAW BYTES through
    `os.environb` (R15 P1-3: a percent-encoded non-UTF-8 password such as
    `%ff%80` reaches the child's `os.environb[b"PGPASSWORD"]` exactly, with
    no U+FFFD replacement); PGCONNECT_TIMEOUT=10 is forced; the client is
    appended `-w -d <clean>`.
    """
    if not cmd:
        return 127
    url = os.environ.get("SPAWN_DATABASE_URL", "")
    if url == "" or url.strip() == "" or "\x00" in url:
        return 1
    if url.startswith(("postgres://", "postgresql://")):
        parsed = parse_db_uri(url)
    else:
        parsed = parse_db_conninfo(url)
    if parsed is None:
        return 1
    clean_url, pg_pass = parsed
    if not clean_url or clean_url.startswith("-"):
        return 1
    # R15 P1-3: a bytes environment preserves the exact decoded password
    # bytes across execve; str env would UTF-8-encode a decoded str and the
    # byte parser deliberately never produced a replacement-decoded str.
    envb = dict(os.environb)
    envb[b"PGCONNECT_TIMEOUT"] = b"10"
    if pg_pass is not None:
        envb[b"PGPASSWORD"] = pg_pass
    else:
        envb.pop(b"PGPASSWORD", None)
    try:
        os.execvpe(cmd[0], cmd + ["-w", "-d", clean_url], envb)
    except OSError:
        return 127
    return 127


def main(argv):
    if len(argv) >= 1 and argv[0] == "--check":
        if len(argv) != 2:
            return 2
        return mode_check(argv[1])
    if len(argv) >= 1 and argv[0] == "--get":
        if len(argv) != 3:
            return 2
        return mode_get(argv[1], argv[2])
    if len(argv) >= 1 and argv[0] == "--dump":
        if len(argv) != 2:
            return 2
        return mode_dump(argv[1])
    if len(argv) >= 1 and argv[0] == "--exec":
        if len(argv) < 4 or argv[2] != "--":
            return 2
        return mode_exec(argv[1], argv[2:])
    if len(argv) >= 1 and argv[0] == "--db-exec":
        if len(argv) < 3 or argv[1] != "--":
            return 2
        return mode_db_exec(argv[2:])
    return 2


try:
    sys.exit(main(sys.argv[1:]))
except SystemExit:
    raise
except Exception:
    sys.exit(1)
PY
}

# read_env_var_from_file <file> <key> <out_var> [found_var]: reads ONE key via
# the unified checked_env_python --get engine (same nonblocking regular-file
# guard and byte limits as every other mode). It never sources the file and
# never prints its value; last match wins inside the engine. The optional 4th
# out-param is set to 1 when the key is assigned at least once (even to an
# empty value) and 0 when it is absent/missing/unreadable. R14 P1-3 protocol
# over a dynamic FD process substitution with the producer's exit status
# captured by wait:
#   return 0  -> state found (out=value, found_var=1) or absent (out="", 0)
#   return 3  -> the file does not exist (out="", found_var=0)
#   return 1  -> any guard failure / malformed stream / producer nonzero
#                without the matching token+rc contract (out="", 0)
# Required callers append `|| die "could not read <KEY> from <file>"` so any
# rc 1 or 3 stops the deploy fail-closed; optional callers map rc 3 to
# absent and fail closed on rc 1.
read_env_var_from_file() {
  local file=$1 key=$2 out_var=$3 found_var=${4-}
  local _rev_state="" _rev_value="" _rev_end="" _rev_rc=0
  local _rev_fd="" _rev_pid=""
  # R15 P2-1: the dynamic-FD open itself is guarded. If FD allocation or the
  # process-substitution pipe fails (e.g. a tight ulimit -n), classify the
  # read as rc 1 (out/found reset) instead of letting a bare failing `exec`
  # trip errexit and kill the whole deploy shell. The outer exec carries NO
  # `2>/dev/null` (see the footgun note below); only the producer's stderr is
  # discarded by the inner redirect.
  if ! exec {_rev_fd}< <(checked_env_python --get "$file" "$key" 2>/dev/null); then
    printf -v "$out_var" '%s' ''
    if [ -n "$found_var" ]; then printf -v "$found_var" '%s' '0'; fi
    return 1
  fi
  _rev_pid=$!
  IFS= read -r -d '' _rev_state <&"$_rev_fd" || _rev_state=""
  IFS= read -r -d '' _rev_value <&"$_rev_fd" || _rev_value=""
  IFS= read -r -d '' _rev_end <&"$_rev_fd" || _rev_end=""
  # NB: never attach `2>/dev/null` to this redirection-only `exec` close:
  # `exec` with redirections and no command applies them to the whole shell,
  # so the redirect would permanently send stderr to /dev/null and silence
  # every later `die` message (the R14-4 required-caller suffix teeth catch
  # this). Closing one freshly allocated FD does not need error suppression.
  exec {_rev_fd}>&- || true
  wait "$_rev_pid" 2>/dev/null || _rev_rc=$?
  if [ "$_rev_state" = "found" ] && [ "$_rev_end" = "END" ] && [ "$_rev_rc" -eq 0 ]; then
    printf -v "$out_var" '%s' "$_rev_value"
    if [ -n "$found_var" ]; then
      # The internal token vars are deliberately not named `found`:
      # `printf -v` assigns in this scope, and a caller's out-param may
      # itself be called `found` (a local would otherwise shadow it).
      printf -v "$found_var" '%s' '1'
    fi
    return 0
  fi
  if [ "$_rev_state" = "absent" ] && [ "$_rev_end" = "END" ] && [ "$_rev_rc" -eq 0 ]; then
    printf -v "$out_var" '%s' ''
    if [ -n "$found_var" ]; then
      printf -v "$found_var" '%s' '0'
    fi
    return 0
  fi
  if [ "$_rev_state" = "missing" ] && [ "$_rev_end" = "END" ] && [ "$_rev_rc" -eq 3 ]; then
    printf -v "$out_var" '%s' ''
    if [ -n "$found_var" ]; then
      printf -v "$found_var" '%s' '0'
    fi
    return 3
  fi
  printf -v "$out_var" '%s' ''
  if [ -n "$found_var" ]; then
    printf -v "$found_var" '%s' '0'
  fi
  return 1
}

# deploy_with_db <cmd...>: run a database client against the ONE
# startup-resolved SPAWN_DATABASE_URL (R14 P1-7). The checked_env_python
# --db-exec mode parses the URI or strict libpq conninfo, extracts the
# password into PGPASSWORD (never the argv URL), forces
# PGCONNECT_TIMEOUT=10 and appends `-w -d <clean URL>` before exec. This is
# the deploy.sh replacement for deploy/backup/lib.sh's with_db at the two
# in-file call sites; lib.sh's own with_db/pg_split (naive userinfo regex)
# stays untouched for the backup library and the offline E2E harness.
deploy_with_db() {
  checked_env_python --db-exec -- "$@"
}

# trim_ends <text> <out_var>: strip ONLY leading and trailing POSIX
# whitespace with the parameter-expansion idiom (no pipe, no `tr`). An
# interior CR or other control byte is deliberately preserved: the strict
# numeric/span checks must reject `2<CR>h` instead of silently rewriting it
# to `2h`. A CRLF line-end CR is already removed by the env-file reader; this
# trims any remaining end whitespace (spaces, tabs, CR, ...).
trim_ends() {
  local val=$1 out_var=$2
  val=${val#"${val%%[![:space:]]*}"}
  val=${val%"${val##*[![:space:]]}"}
  printf -v "$out_var" '%s' "$val"
}

# validate_persisted_integrate_drain_secs [env-file]: R8-1 fail-closed
# validation of the SPAWN_INTEGRATE_DRAIN_SECS persisted in the live
# EnvironmentFile — the same key the spawn-integrate unit's EnvironmentFile
# feeds and crates/spawn-cli/src/integrate.rs::drain_secs bounds to 1..=86400.
# It is called once right after spawn.env is sourced (before backup/build) and
# again at the top of hold_landings immediately after hold_cas_or_die (before
# the mode decision, any MainPID read, hold mutation or stop), so a rewrite of
# spawn.env during the build is caught before the integrator is touched.
#
# Two observations are checked whenever either says the key is present: a fresh
# read_env_var_from_file of the file (authoritative current bytes — the second
# call sees a mid-build edit, with the 4th found flag distinguishing an empty
# assignment from an absent key) and the persisted_integrate_drain_* globals
# captured while sourcing spawn.env at startup (the pre-build record). Only
# END whitespace is trimmed via trim_ends; an interior CR/control byte survives
# and fails the strict decimal check. The caller's invocation value is
# deliberately NOT validated here: invocation env wins via the capture/restore
# around the source block, and an invocation-only invalid/zero/empty value
# keeps the warn + 7200 fallback in effective_units_stop_secs while the
# persisted file is unset/valid.
validate_persisted_integrate_drain_secs() {
  local env_file=$live/spawn.env
  local file_raw="" file_found=0 cap_raw="" cap_found=0
  local check_i candidate="" trimmed="" norm=""
  read_env_var_from_file "$env_file" SPAWN_INTEGRATE_DRAIN_SECS file_raw file_found ||
    die "could not read SPAWN_INTEGRATE_DRAIN_SECS from $env_file"
  if [ "${persisted_integrate_drain_set-}" = set ]; then
    cap_raw=${persisted_integrate_drain_val-}
    cap_found=1
  fi
  if [ "$file_found" -ne 1 ] && [ "$cap_found" -ne 1 ]; then
    return 0
  fi
  # Validate each observed spelling: 1 = the fresh file read (current state),
  # 2 = the startup source capture. Both must satisfy the persisted bound.
  for check_i in 1 2; do
    if [ "$check_i" -eq 1 ]; then
      [ "$file_found" -eq 1 ] || continue
      candidate=$file_raw
    else
      [ "$cap_found" -eq 1 ] || continue
      candidate=$cap_raw
    fi
    trim_ends "$candidate" trimmed
    if [[ ! $trimmed =~ ^[0-9]+$ ]]; then
      die "$env_file: SPAWN_INTEGRATE_DRAIN_SECS='$candidate' is not a valid persisted integrator drain: after trimming only leading/trailing whitespace it must be a base-10 whole number in the 1..86400 range (parity with crates/spawn-cli/src/integrate.rs::drain_secs); refused spellings include 0, 0000, an empty value, non-numeric bytes, an interior carriage return, 86401 and more than 9 digits; no hold was taken and the integrator was not touched"
    fi
    norm=${trimmed#"${trimmed%%[!0]*}"}
    if [ -z "$norm" ] || [ "${#norm}" -gt 9 ] || [ "$norm" -lt 1 ] || [ "$norm" -gt 86400 ]; then
      die "$env_file: SPAWN_INTEGRATE_DRAIN_SECS='$candidate' is outside the persisted integrator drain bound 1..86400 (parity with crates/spawn-cli/src/integrate.rs::drain_secs); refused spellings include 0, 0000, an empty value, 86401 and more than 9 digits; no hold was taken and the integrator was not touched"
    fi
  done
  return 0
}

# valid_serve_token <token>: visible ASCII only (no spaces, newlines, or control bytes).
valid_serve_token() {
  local tok=$1 LC_ALL=C
  [ -n "$tok" ] && [[ $tok =~ ^[!-~]+$ ]]
}

# format_serve_token_line <token> <out_var>: format SPAWN_SERVE_TOKEN=... without printing.
format_serve_token_line() {
  local tok=$1 out_var=$2 escaped=""
  case $tok in
  *\'* | *\"* | *\\* | *\#*)
    if [[ $tok != *\'* ]]; then
      printf -v "$out_var" "SPAWN_SERVE_TOKEN='%s'" "$tok"
    else
      escaped=${tok//\\/\\\\}
      escaped=${escaped//\"/\\\"}
      printf -v "$out_var" 'SPAWN_SERVE_TOKEN="%s"' "$escaped"
    fi
    ;;
  *)
    printf -v "$out_var" 'SPAWN_SERVE_TOKEN=%s' "$tok"
    ;;
  esac
}

# check_node_edge_env_clean <edge_env> <prefix>: enforce regular-file and zero-DB boundary.
check_node_edge_env_clean() {
  local edge_env=$1 prefix=$2
  if [ -L "$edge_env" ]; then
    printf '%s %s must be a regular file, not a symlink\n' "$prefix" "$edge_env" >&2
    return 1
  fi
  if [ -e "$edge_env" ] && [ ! -f "$edge_env" ]; then
    printf '%s %s must be a regular file\n' "$prefix" "$edge_env" >&2
    return 1
  fi
  if [ -f "$edge_env" ]; then
    if [ ! -r "$edge_env" ]; then
      printf '%s %s is not readable\n' "$prefix" "$edge_env" >&2
      return 1
    fi
    if grep -qiE 'DATABASE_URL|spawn\.env' "$edge_env"; then
      printf '%s %s references DATABASE_URL or spawn.env (zero-DB boundary violated; contents not printed)\n' "$prefix" "$edge_env" >&2
      return 1
    fi
  fi
  return 0
}

# check_phase2_edge_auth: pure read-only preflight for SPAWN_SERVE_TOKEN sync into
# node-edge.env (zero disk writes, zero secret echo).
check_phase2_edge_auth() {
  local spawn_env=$live/spawn.env edge_env edge_dir parent spawn_tok="" edge_tok=""
  edge_env=$(node_edge_env_path)
  edge_dir=$(dirname "$edge_env")
  check_node_edge_env_clean "$edge_env" "deploy: precheck failed:" || return 1
  if [ -e "$spawn_env" ] && [ ! -r "$spawn_env" ]; then
    printf 'deploy: precheck failed: %s is not readable\n' "$spawn_env" >&2
    return 1
  fi
  read_env_var_from_file "$spawn_env" SPAWN_SERVE_TOKEN spawn_tok || {
    local _rea_rc=$?
    if [ "$_rea_rc" -eq 3 ]; then
      # spawn.env absent: the token is simply not provisioned yet.
      spawn_tok=""
    else
      printf 'deploy: precheck failed: cannot read SPAWN_SERVE_TOKEN from %s (reader exit %s)\n' "$spawn_env" "$_rea_rc" >&2
      return 1
    fi
  }
  if [ -n "$spawn_tok" ]; then
    if ! valid_serve_token "$spawn_tok"; then
      printf 'deploy: precheck failed: SPAWN_SERVE_TOKEN in %s contains invalid whitespace or control characters (not printed)\n' "$spawn_env" >&2
      return 1
    fi
    if [ -f "$edge_env" ]; then
      read_env_var_from_file "$edge_env" SPAWN_SERVE_TOKEN edge_tok || {
        local _rea_rc=$?
        if [ "$_rea_rc" -eq 3 ]; then edge_tok=""
        else
          printf 'deploy: precheck failed: cannot read SPAWN_SERVE_TOKEN from %s (reader exit %s)\n' "$edge_env" "$_rea_rc" >&2
          return 1
        fi
      }
      if [ "$edge_tok" != "$spawn_tok" ] || [ "$(file_mode_octal "$edge_env")" != "600" ]; then
        if [ ! -w "$edge_dir" ] || [ ! -w "$edge_env" ]; then
          printf 'deploy: precheck failed: cannot sync SPAWN_SERVE_TOKEN into %s (not writable)\n' "$edge_env" >&2
          return 1
        fi
        say "phase2 cutover precheck note: SPAWN_SERVE_TOKEN in $spawn_env will be synced into $edge_env (mode 0600) on go-uds deploy"
      fi
    else
      if [ -L "$edge_dir" ] && [ ! -d "$edge_dir" ]; then
        printf 'deploy: precheck failed: %s is a broken symlink\n' "$edge_dir" >&2
        return 1
      fi
      if [ -e "$edge_dir" ]; then
        if [ ! -d "$edge_dir" ] || [ ! -w "$edge_dir" ]; then
          printf 'deploy: precheck failed: cannot create %s (%s not writable directory)\n' "$edge_env" "$edge_dir" >&2
          return 1
        fi
      else
        parent=$(nearest_existing_path "$edge_dir")
        if [ ! -d "$parent" ] || [ ! -w "$parent" ]; then
          printf 'deploy: precheck failed: cannot create %s (parent %s not writable)\n' "$edge_env" "$parent" >&2
          return 1
        fi
      fi
      say "phase2 cutover precheck note: $edge_env is absent; SPAWN_SERVE_TOKEN from $spawn_env will be provisioned into $edge_env (mode 0600) on go-uds deploy"
    fi
  elif [ -f "$edge_env" ]; then
    read_env_var_from_file "$edge_env" SPAWN_SERVE_TOKEN edge_tok || {
      local _rea_rc=$?
      if [ "$_rea_rc" -eq 3 ]; then edge_tok=""
      else
        printf 'deploy: precheck failed: cannot read SPAWN_SERVE_TOKEN from %s (reader exit %s)\n' "$edge_env" "$_rea_rc" >&2
        return 1
      fi
    }
    if [ -n "$edge_tok" ] && ! valid_serve_token "$edge_tok"; then
      printf 'deploy: precheck failed: SPAWN_SERVE_TOKEN in %s contains invalid whitespace or control characters (not printed)\n' "$edge_env" >&2
      return 1
    fi
  fi
  return 0
}

# sync_node_edge_env: if spawn.env defines SPAWN_SERVE_TOKEN, atomically sync ONLY
# SPAWN_SERVE_TOKEN into node-edge.env with strict 0600 permissions and zero DB vars.
sync_node_edge_env() {
  local spawn_env=$live/spawn.env edge_env edge_dir spawn_tok="" token_line="" mode="" rc=0
  edge_env=$(node_edge_env_path)
  edge_dir=$(dirname "$edge_env")
  check_node_edge_env_clean "$edge_env" "deploy: error:" ||
    die "phase2 edge auth refused: $edge_env failed safety check (zero-DB boundary / regular file required)"
  if [ -e "$spawn_env" ] && [ ! -r "$spawn_env" ]; then
    die "phase2 edge auth refused: $spawn_env is not readable"
  fi
  read_env_var_from_file "$spawn_env" SPAWN_SERVE_TOKEN spawn_tok || {
    rc=$?
    if [ "$rc" -eq 3 ]; then
      # spawn.env absent: nothing to sync.
      spawn_tok=""
    else
      die "phase2 edge auth refused: could not read SPAWN_SERVE_TOKEN from $spawn_env (reader exit $rc)"
      return 1
    fi
  }
  if [ -z "$spawn_tok" ]; then
    return 0
  fi
  valid_serve_token "$spawn_tok" ||
    die "phase2 edge auth refused: SPAWN_SERVE_TOKEN in $spawn_env contains invalid whitespace or control characters (not printed)"
  format_serve_token_line "$spawn_tok" token_line
  (
    set -euo pipefail
    umask 077
    mkdir -p "$edge_dir"
    tmp=$(mktemp "$edge_dir/.node-edge.env.XXXXXX")
    cleanup_tmp() { rm -f "$tmp"; }
    trap cleanup_tmp EXIT
    if [ -f "$edge_env" ]; then
      while IFS= read -r line || [ -n "$line" ]; do
        line=${line%$'\r'}
        if [[ $line =~ ^[[:space:]]*(export[[:space:]]+)?SPAWN_SERVE_TOKEN= ]]; then
          continue
        fi
        printf '%s\n' "$line" >>"$tmp"
      done <"$edge_env"
    fi
    printf '%s\n' "$token_line" >>"$tmp"
    chmod 0600 "$tmp"
    if grep -qiE 'DATABASE_URL|spawn\.env' "$tmp"; then
      exit 1
    fi
    if [ -f "$edge_env" ] && cmp -s "$tmp" "$edge_env"; then
      rm -f "$tmp"
      chmod 0600 "$edge_env"
      exit 0
    fi
    mv -f "$tmp" "$edge_env"
    chmod 0600 "$edge_env"
    exit 10
  ) || rc=$?
  case $rc in
  0 | 10) ;;
  *) die "phase2 edge auth refused: failed to sync SPAWN_SERVE_TOKEN into $edge_env cleanly" ;;
  esac
  mode=$(file_mode_octal "$edge_env")
  if [ ! -f "$edge_env" ] || [ -L "$edge_env" ] ||
    grep -qiE 'DATABASE_URL|spawn\.env' "$edge_env" ||
    [ "$mode" != "600" ]; then
    die "phase2 edge auth failed post-sync verification for $edge_env (mode ${mode:-unknown})"
  fi
  if [ "$rc" -eq 10 ]; then
    say "phase2 edge auth: synced SPAWN_SERVE_TOKEN into $edge_env (mode 0600)"
  else
    say "phase2 edge auth: $edge_env already in sync (mode 0600)"
  fi
}

# check_phase2_cutover [<units-dir>]: pure read-only preflight before opt-in
# go-uds cutover (zero lock, zero systemctl calls, zero host modifications,
# zero secret/line echo).
check_phase2_cutover() {
  local units_dir=${1-}
  [ -n "$units_dir" ] || units_dir=${SPAWN_DEPLOY_UNITS_DIR:-$repo/deploy/systemd}
  local unit_dir=${SPAWN_UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}
  local node_bin=${SPAWN_NODE_BIN:-$live/bin/spawn-node}
  local bad=0 u conf

  if [ ! -f "$node_bin" ] || [ ! -x "$node_bin" ]; then
    printf 'deploy: precheck failed: missing executable spawn-node binary at %s\n' "$node_bin" >&2
    bad=1
  fi
  if [ ! -d "$units_dir" ]; then
    printf 'deploy: precheck failed: missing systemd units directory %s\n' "$units_dir" >&2
    return 1
  fi
  for u in spawn-core.service spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
    if [ ! -f "$units_dir/$u" ] || [ -L "$units_dir/$u" ]; then
      printf 'deploy: precheck failed: missing regular Phase 2 unit file %s/%s\n' "$units_dir" "$u" >&2
      bad=1
    fi
  done
  for u in spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
    if [ -f "$units_dir/$u" ] && grep -qiE 'spawn\.env|DATABASE_URL' "$units_dir/$u"; then
      printf 'deploy: precheck failed: Go front unit %s/%s references spawn.env or DATABASE_URL\n' "$units_dir" "$u" >&2
      bad=1
    fi
    shopt -s nullglob
    for conf in "$unit_dir/${u}.d"/*.conf; do
      [ -f "$conf" ] || continue
      if grep -qiE 'spawn\.env|DATABASE_URL' "$conf"; then
        printf 'deploy: precheck failed: drop-in %s references spawn.env or DATABASE_URL\n' "$conf" >&2
        bad=1
      fi
    done
    shopt -u nullglob
  done
  if [ -f "$units_dir/spawn-node-out.service" ]; then
    if ! grep -qE '^[[:space:]]*LoadCredential=typesafe\.api-key:/run/keep/typesafe\.api-key[[:space:]]*$' "$units_dir/spawn-node-out.service"; then
      printf 'deploy: precheck failed: %s/spawn-node-out.service missing LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key\n' "$units_dir" >&2
      bad=1
    fi
    if ! grep -qE '^[[:space:]]*RestartPreventExitStatus=243[[:space:]]+78[[:space:]]*$' "$units_dir/spawn-node-out.service"; then
      printf 'deploy: precheck failed: %s/spawn-node-out.service missing RestartPreventExitStatus=243 78\n' "$units_dir" >&2
      bad=1
    fi
  fi
  check_phase2_edge_auth || bad=1
  [ "$bad" -eq 0 ] || return 1
  say "phase2 cutover precheck ok (spawn-node: $node_bin; units: $units_dir)"
  return 0
}

# loopback_http_url <address> <path>: the URL that reaches, from this host,
# a front listening on <address>: a wildcard (0.0.0.0, the unspecified IPv6
# address however written: `[::]`, `[::0]`, `[0:0:0:0:0:0:0:0]`; an empty
# host or a bare port, which jev-relay takes for loopback) is asked on
# loopback; any other address as it is written.
loopback_http_url() {
  local addr=$1 host
  case $addr in
  0.0.0.0:*) addr=127.0.0.1:${addr#0.0.0.0:} ;;
  "["*"]:"*)
    host=${addr%%]:*}
    host=${host#\[}
    [ "$(ipv6_proc_hex "$host" 2>/dev/null)" != 00000000000000000000000000000000 ] || addr="[::1]:${addr##*]:}"
    ;;
  :*) addr=127.0.0.1$addr ;;
  "" | *[!0-9]*) ;;
  *) addr=127.0.0.1:$addr ;;
  esac
  printf 'http://%s%s\n' "$addr" "$2"
}

# systemd_words <string> <out-array>: <string> split into words as systemd
# (v257) splits an Environment= value, extract_first_word() with
# EXTRACT_CUNESCAPE|EXTRACT_UNQUOTE: on unquoted space, tab, newline or
# carriage return; a single- or double-quoted part, anywhere in a word,
# keeps its whitespace and loses its quotes; a backslash, quoted or not,
# starts a C escape ([systemd_cunescape]). An escape it rejects, a quote
# never closed, or a lone backslash at the end ends the line there: that
# word and every one after it are dropped, the words before it kept.
# Bytes, whatever the locale.
systemd_words() {
  local LC_ALL=C
  local sw_s=$1 sw_out=$2 sw_word="" sw_in=0 sw_q="" sw_c sw_i=0 sw_n=${#1} sw_e sw_len
  local sw_words=()
  while [ "$sw_i" -lt "$sw_n" ]; do
    sw_c=${sw_s:sw_i:1}
    sw_i=$((sw_i + 1))
    if [ "$sw_c" = "\\" ]; then
      if ! systemd_cunescape "${sw_s:sw_i:9}"; then
        sw_in=0 sw_q=""
        break
      fi
      sw_word+=$sw_e
      sw_i=$((sw_i + sw_len))
      sw_in=1
    elif [ -n "$sw_q" ]; then
      if [ "$sw_c" = "$sw_q" ]; then sw_q=""; else sw_word+=$sw_c; fi
    else
      case $sw_c in
      " " | $'\t' | $'\n' | $'\r')
        [ "$sw_in" = 0 ] || sw_words+=("$sw_word")
        sw_word="" sw_in=0
        ;;
      \" | \') sw_q=$sw_c sw_in=1 ;;
      *) sw_word+=$sw_c sw_in=1 ;;
      esac
    fi
  done
  [ -n "$sw_q" ] || [ "$sw_in" = 0 ] || sw_words+=("$sw_word")
  eval "$sw_out=(\${sw_words[@]+\"\${sw_words[@]}\"})"
}

# systemd_cunescape <text after a backslash>: the escape it starts, as
# systemd's cunescape_one() (v257) decodes it, in sw_e (bytes), and its
# length after the backslash in sw_len; fails on any other escape. `\a`
# `\b` `\f` `\n` `\r` `\t` `\v` `\\` `\"` `\'`, `\s` (a space); `\xHH` and
# `\OOO` (three octal digits, at most 255) a byte, never NUL; `\uHHHH` and
# `\UHHHHHHHH` a code point in UTF-8, never NUL, `\U` also a valid one
# only (no surrogate, noncharacter or one past 0x10FFFF).
systemd_cunescape() {
  local ce_h ce_v
  sw_len=1
  case ${1:0:1} in
  a) sw_e=$'\a' ;;
  b) sw_e=$'\b' ;;
  f) sw_e=$'\f' ;;
  n) sw_e=$'\n' ;;
  r) sw_e=$'\r' ;;
  t) sw_e=$'\t' ;;
  v) sw_e=$'\v' ;;
  \\) sw_e=\\ ;;
  \") sw_e=\" ;;
  \') sw_e=\' ;;
  s) sw_e=" " ;;
  x)
    ce_h=${1:1:2}
    [[ $ce_h =~ ^[0-9A-Fa-f]{2}$ ]] && [ "$((16#$ce_h))" -ne 0 ] || return 1
    printf -v sw_e '%b' "\\x$ce_h"
    sw_len=3
    ;;
  [0-7])
    ce_h=${1:0:3}
    [[ $ce_h =~ ^[0-7]{3}$ ]] || return 1
    ce_v=$((8#$ce_h))
    [ "$ce_v" -ne 0 ] && [ "$ce_v" -le 255 ] || return 1
    printf -v ce_h '%02x' "$ce_v"
    printf -v sw_e '%b' "\\x$ce_h"
    sw_len=3
    ;;
  u)
    ce_h=${1:1:4}
    [[ $ce_h =~ ^[0-9A-Fa-f]{4}$ ]] && [ "$((16#$ce_h))" -ne 0 ] || return 1
    utf8_bytes "$((16#$ce_h))"
    sw_len=5
    ;;
  U)
    ce_h=${1:1:8}
    [[ $ce_h =~ ^[0-9A-Fa-f]{8}$ ]] || return 1
    ce_v=$((16#$ce_h))
    [ "$ce_v" -ne 0 ] && unichar_is_valid "$ce_v" || return 1
    utf8_bytes "$ce_v"
    sw_len=9
    ;;
  *) return 1 ;;
  esac
}

# unichar_is_valid <code point>: as systemd's unichar_is_valid(): below
# 0x110000, no UTF-16 surrogate, no noncharacter (U+FDD0..U+FDEF, U+xFFFE,
# U+xFFFF).
unichar_is_valid() {
  [ "$1" -lt 1114112 ] && [ "$(($1 & 0xFFFFF800))" -ne 55296 ] &&
    { [ "$1" -lt 64976 ] || [ "$1" -gt 65007 ]; } && [ "$(($1 & 0xFFFE))" -ne 65534 ]
}

# utf8_bytes <code point>: its UTF-8 encoding in sw_e, whatever the locale
# (systemd's utf8_encode_unichar(), which checks nothing).
utf8_bytes() {
  local ub_c=$1 ub_f
  if [ "$ub_c" -lt 128 ]; then
    printf -v ub_f '\\x%02x' "$ub_c"
  elif [ "$ub_c" -lt 2048 ]; then
    printf -v ub_f '\\x%02x\\x%02x' "$((0xC0 | ub_c >> 6))" "$((0x80 | (ub_c & 63)))"
  elif [ "$ub_c" -lt 65536 ]; then
    printf -v ub_f '\\x%02x\\x%02x\\x%02x' "$((0xE0 | ub_c >> 12))" "$((0x80 | (ub_c >> 6 & 63)))" "$((0x80 | (ub_c & 63)))"
  else
    printf -v ub_f '\\x%02x\\x%02x\\x%02x\\x%02x' "$((0xF0 | ub_c >> 18))" "$((0x80 | (ub_c >> 12 & 63)))" \
      "$((0x80 | (ub_c >> 6 & 63)))" "$((0x80 | (ub_c & 63)))"
  fi
  printf -v sw_e '%b' "$ub_f"
}

# utf8_valid <string>: whether <string> is valid UTF-8 as systemd's
# utf8_is_valid() takes it (no overlong form, every code point
# [unichar_is_valid]); an assignment that is not, systemd ignores.
utf8_valid() {
  local LC_ALL=C
  local uv_s=$1 uv_i=0 uv_n=${#1} uv_b uv_need uv_cp uv_min
  while [ "$uv_i" -lt "$uv_n" ]; do
    printf -v uv_b '%d' "'${uv_s:uv_i:1}"
    uv_i=$((uv_i + 1))
    [ "$uv_b" -ge 0 ] || uv_b=$((uv_b + 256))
    if [ "$uv_b" -lt 128 ]; then
      continue
    elif [ "$uv_b" -ge 194 ] && [ "$uv_b" -le 223 ]; then
      uv_need=1 uv_cp=$((uv_b & 31)) uv_min=128
    elif [ "$uv_b" -ge 224 ] && [ "$uv_b" -le 239 ]; then
      uv_need=2 uv_cp=$((uv_b & 15)) uv_min=2048
    elif [ "$uv_b" -ge 240 ] && [ "$uv_b" -le 244 ]; then
      uv_need=3 uv_cp=$((uv_b & 7)) uv_min=65536
    else
      return 1
    fi
    while [ "$uv_need" -gt 0 ]; do
      [ "$uv_i" -lt "$uv_n" ] || return 1
      printf -v uv_b '%d' "'${uv_s:uv_i:1}"
      uv_i=$((uv_i + 1))
      [ "$uv_b" -ge 0 ] || uv_b=$((uv_b + 256))
      [ "$uv_b" -ge 128 ] && [ "$uv_b" -le 191 ] || return 1
      uv_cp=$((uv_cp << 6 | (uv_b & 63)))
      uv_need=$((uv_need - 1))
    done
    [ "$uv_cp" -ge "$uv_min" ] && unichar_is_valid "$uv_cp" || return 1
  done
}

# unit_file_logical_lines <file> <out-array>: <file>'s lines as systemd
# (v257, config_parse()) joins them before it parses any, in its order: a
# line whose first character past whitespace is `#` or `;` is skipped,
# inside a continuation too (which stays open), checked on the line as
# read (a UTF-8 BOM before the `#` is no whitespace: not a comment); then
# the first line found to start with a UTF-8 BOM (EF BB BF, at its very
# first byte) loses it, and no later BOM is dropped (bom_seen); a line
# ending in an odd number of backslashes continues on the next one, that
# backslash replaced by a space; a continuation still open at the end of
# the file is a line of its own. A trailing carriage return is dropped.
# Bytes, whatever the locale.
unit_file_logical_lines() {
  local LC_ALL=C
  local ufl_raw ufl_lead ufl_tail ufl_cont="" ufl_open=0 ufl_bom=0 ufl_ws=$' \t\n\r'
  local ufl_lines=()
  while IFS= read -r ufl_raw || [ -n "$ufl_raw" ]; do
    ufl_raw=${ufl_raw%$'\r'}
    ufl_lead=${ufl_raw#"${ufl_raw%%[!"$ufl_ws"]*}"}
    case $ufl_lead in [#\;]*) continue ;; esac
    if [ "$ufl_bom" = 0 ] && [ "${ufl_raw:0:3}" = $'\xef\xbb\xbf' ]; then
      ufl_raw=${ufl_raw:3} ufl_bom=1
    fi
    ufl_raw=$ufl_cont$ufl_raw
    ufl_tail=${ufl_raw##*[!\\]}
    if [ $((${#ufl_tail} % 2)) -eq 1 ]; then
      ufl_cont="${ufl_raw%?} " ufl_open=1
      continue
    fi
    ufl_lines+=("$ufl_raw")
    ufl_cont="" ufl_open=0
  done <"$1"
  [ "$ufl_open" = 0 ] || ufl_lines+=("$ufl_cont")
  eval "$2=(\${ufl_lines[@]+\"\${ufl_lines[@]}\"})"
}

# read_unit_env_setting <unit> <env-file> <key> <default> <out-var>: the
# value of <key> that <unit> runs with, composed as systemd composes it from
# the unit installed in $SPAWN_UNIT_DIR (never from this shell's environment:
# no unit inherits it), without sourcing a file or printing a value; an
# empty value counts as unset. Each over the one before: <default>; the
# `[Service]` Environment= lines of the unit file, then of its drop-ins in
# name order (an empty `Environment=` drops every assignment before it);
# then the EnvironmentFile= files, which systemd applies over every
# Environment=: the unit file's (<env-file> when the unit file is not
# installed), then the drop-ins' (an empty `EnvironmentFile=` drops the
# files before it), each path read as systemd reads it
# ([unit_env_file_path]: specifiers, `-`, absolute or ignored, never
# unquoted). Each file is read in systemd's logical lines, continuations
# joined and comments skipped ([unit_file_logical_lines]), before any
# directive is parsed. A directive may have spaces around its `=`; Environment=
# words are split, unquoted and unescaped as systemd does
# ([systemd_words]), and one that is not valid UTF-8 is ignored.
read_unit_env_setting() {
  local rues_unit=$1 rues_fallback=$2 rues_key=$3 rues_default=$4 rues_out=$5
  local rues_dir rues_conf rues_line rues_word rues_val=$4 rues_found rues_file rues_section rues_name
  local rues_words=() rues_files=() rues_sources=() rues_lines=()
  rues_dir=${SPAWN_UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}
  if [ -f "$rues_dir/$rues_unit" ]; then
    rues_sources=("$rues_dir/$rues_unit")
  elif [ -n "$rues_fallback" ]; then
    rues_files=("$rues_fallback")
  fi
  for rues_conf in "$rues_dir/$rues_unit.d"/*.conf; do
    [ ! -f "$rues_conf" ] || rues_sources+=("$rues_conf")
  done
  for rues_conf in ${rues_sources[@]+"${rues_sources[@]}"}; do
    [ -r "$rues_conf" ] || continue
    rues_section=""
    unit_file_logical_lines "$rues_conf" rues_lines
    for rues_line in ${rues_lines[@]+"${rues_lines[@]}"}; do
      rues_line=${rues_line#"${rues_line%%[![:space:]]*}"}
      rues_line=${rues_line%"${rues_line##*[![:space:]]}"}
      case $rues_line in
      "["*"]")
        rues_section=$rues_line
        continue
        ;;
      esac
      [ "$rues_section" = "[Service]" ] || continue
      case $rues_line in *=*) ;; *) continue ;; esac
      rues_name=${rues_line%%=*}
      rues_name=${rues_name%"${rues_name##*[![:space:]]}"}
      rues_line=${rues_line#*=}
      rues_line=${rues_line#"${rues_line%%[![:space:]]*}"}
      case $rues_name in
      Environment)
        if [ -z "$rues_line" ]; then
          rues_val=$rues_default
          continue
        fi
        systemd_words "$rues_line" rues_words
        for rues_word in ${rues_words[@]+"${rues_words[@]}"}; do
          # An assignment that is not valid UTF-8, systemd ignores.
          case $rues_word in "$rues_key="*) utf8_valid "$rues_word" || continue ;; esac
          case $rues_word in
          "$rues_key="?*) rues_val=${rues_word#*=} ;;
          "$rues_key=") rues_val=$rues_default ;;
          esac
        done
        ;;
      EnvironmentFile)
        if [ -z "$rues_line" ]; then
          rues_files=()
          continue
        fi
        unit_env_file_path "$rues_line" rues_file || continue
        rues_files+=("$rues_file")
        ;;
      esac
    done
  done
  for rues_file in ${rues_files[@]+"${rues_files[@]}"}; do
    # R15 P1-1: NO `[ ! -f ] || [ ! -r ]` pre-skip here. The unified
    # read_env_var_from_file engine classifies EVERY path directly: rc 3
    # (missing/ENOENT, incl. a dangling symlink) -> continue; rc 0 ->
    # adopt a non-empty value; ANY other nonzero (rc 1: chmod-000
    # unreadable, FIFO/dir/socket, corrupt/NUL/non-UTF-8/oversized file or
    # producer failure) -> the block below emits the stderr diagnostic and
    # returns 1, so the restart call sites' `|| return` propagates the
    # failure instead of silently keeping the default address.
    rues_found=""
    read_env_var_from_file "$rues_file" "$rues_key" rues_found || {
      local rues_rc=$?
      if [ "$rues_rc" -eq 3 ]; then continue; fi
      printf 'deploy: precheck failed: cannot read %s from %s (reader exit %s)\n' "$rues_key" "$rues_file" "$rues_rc" >&2
      return 1
    }
    [ -z "$rues_found" ] || rues_val=$rues_found
  done
  printf -v "$rues_out" '%s' "$rues_val"
}

# unit_env_file_path <value> <out-var>: the file an `EnvironmentFile=<value>`
# names, as systemd (v257, config_parse_unit_env_file) reads it: the
# specifiers expanded in one pass (`%%`, `%h`, `%t`; any other, which this
# cannot resolve, fails), then one leading `-` dropped (the file may be
# missing); nothing unquoted. Fails unless the path is absolute and
# normalized (no `..` component), where systemd ignores the line.
unit_env_file_path() {
  local uef_in=$1 uef_out="" uef_c uef_i=0
  while [ "$uef_i" -lt "${#uef_in}" ]; do
    uef_c=${uef_in:uef_i:1}
    uef_i=$((uef_i + 1))
    if [ "$uef_c" != % ]; then
      uef_out+=$uef_c
      continue
    fi
    uef_c=${uef_in:uef_i:1}
    uef_i=$((uef_i + 1))
    case $uef_c in
    %) uef_out+=% ;;
    h) uef_out+=$HOME ;;
    t) uef_out+=${XDG_RUNTIME_DIR:-/run/user/$(id -u)} ;;
    *) return 1 ;;
    esac
  done
  uef_out=${uef_out#-}
  case $uef_out in
  /*) ;;
  *) return 1 ;;
  esac
  case /$uef_out/ in */../*) return 1 ;; esac
  printf -v "$2" '%s' "$uef_out"
}

# http_front_answers <url> <max-time> [<code>]: whether a front answers HTTP
# at <url> within <max-time> seconds, with any status, or with <code>.
# `--disable` first: no ~/.curlrc (a retry, say) may stretch the probe past
# its `--max-time`; and no proxy: the probe goes to the front itself.
http_front_answers() {
  local code
  code=$(curl --disable --noproxy '*' --silent --output /dev/null --write-out '%{http_code}' --max-time "$2" "$1") || true
  if [ -n "${3-}" ]; then
    [ "$code" = "$3" ]
  else
    [[ $code =~ ^[1-5][0-9][0-9]$ ]]
  fi
}

# uds_front_answers <socket> <path> <max-time>: whether a front answers
# <path> with a success on the Unix socket <socket> (a socket, not a
# symlink to one) within <max-time> seconds.
uds_front_answers() {
  [ -S "$1" ] && [ ! -L "$1" ] &&
    curl --disable --noproxy '*' --silent --fail --max-time "$3" --unix-socket "$1" -o /dev/null "http://localhost$2"
}

# unit_runtime_state <unit>: `<LoadState> <ActiveState> <SubState>
# <MainPID>` of <unit>, in one question to systemd (fails when it cannot be
# asked).
unit_runtime_state() {
  local out line load="" active="" sub="" pid=""
  out=$(systemctl --user show --property=LoadState --property=ActiveState \
    --property=SubState --property=MainPID "$1") || return 1
  while IFS= read -r line; do
    case $line in
    LoadState=*) load=${line#*=} ;;
    ActiveState=*) active=${line#*=} ;;
    SubState=*) sub=${line#*=} ;;
    MainPID=*) pid=${line#*=} ;;
    esac
  done <<<"$out"
  printf '%s %s %s %s\n' "${load:-not-found}" "${active:-inactive}" "${sub:-dead}" "${pid:-0}"
}

# little_endian: whether this host keeps a word's low byte first; the
# kernel prints each address word of /proc/net/tcp{,6} in host order.
little_endian() {
  [ "$(printf '\001\000' | od -An -tu2 | tr -d ' ')" = 1 ]
}

# ipv4_proc_hex <a.b.c.d>: that address as /proc/net/tcp prints it.
ipv4_proc_hex() {
  local a b c d part
  IFS=. read -r a b c d <<<"$1"
  for part in "$a" "$b" "$c" "$d"; do
    [[ $part =~ ^[0-9]{1,3}$ ]] && [ "$((10#$part))" -le 255 ] || return 1
  done
  if little_endian; then
    printf '%02X%02X%02X%02X\n' "$((10#$d))" "$((10#$c))" "$((10#$b))" "$((10#$a))"
  else
    printf '%02X%02X%02X%02X\n' "$((10#$a))" "$((10#$b))" "$((10#$c))" "$((10#$d))"
  fi
}

# ipv6_proc_hex <address>: an IPv6 address (RFC 4291 text: hex groups of
# one to four digits in either case, one `::` for a run of zero groups, an
# IPv4 tail `a.b.c.d`; no zone `%...`) as /proc/net/tcp6 prints it: four
# 32-bit words, each of 8 upper-case hex digits in host byte order. Fails
# on anything else.
ipv6_proc_hex() {
  local addr=$1 head tail v4 a b c d part g k hi lo order
  local groups=() head_groups=() tail_groups=()
  [[ $addr =~ ^[0-9A-Fa-f:.]+$ ]] || return 1
  case $addr in *:*) ;; *) return 1 ;; esac
  if [[ $addr == *.* ]]; then
    v4=${addr##*:}
    [ "$v4" != "$addr" ] || return 1
    IFS=. read -r a b c d part <<<"$v4"
    [ -z "$part" ] && [[ $v4 =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]] || return 1
    for part in "$a" "$b" "$c" "$d"; do
      [[ $part =~ ^(0|[1-9][0-9]{0,2})$ ]] && [ "$part" -le 255 ] || return 1
    done
    addr=${addr%:*}:$(printf '%x:%x' "$((a * 256 + b))" "$((c * 256 + d))")
  fi
  case $addr in
  *::*::* | *:::*) return 1 ;;
  *::*)
    head=${addr%%::*}
    tail=${addr#*::}
    [ -z "$head" ] || IFS=: read -r -a head_groups <<<"$head:"
    [ -z "$tail" ] || IFS=: read -r -a tail_groups <<<"$tail:"
    [ "$head" = "${head%:}" ] && [ "$tail" = "${tail%:}" ] && [ "$head" = "${head#:}" ] && [ "$tail" = "${tail#:}" ] || return 1
    [ "$((${#head_groups[@]} + ${#tail_groups[@]}))" -le 7 ] || return 1
    groups=(${head_groups[@]+"${head_groups[@]}"})
    for ((k = ${#head_groups[@]} + ${#tail_groups[@]}; k < 8; k++)); do groups+=(0); done
    groups+=(${tail_groups[@]+"${tail_groups[@]}"})
    ;;
  *)
    [ "$addr" = "${addr%:}" ] && [ "$addr" = "${addr#:}" ] || return 1
    IFS=: read -r -a groups <<<"$addr:"
    [ "${#groups[@]}" -eq 8 ] || return 1
    ;;
  esac
  for g in "${groups[@]}"; do
    [[ $g =~ ^[0-9A-Fa-f]{1,4}$ ]] || return 1
  done
  if little_endian; then order=le; else order=be; fi
  for k in 0 2 4 6; do
    hi=$((16#${groups[k]}))
    lo=$((16#${groups[k + 1]}))
    if [ "$order" = le ]; then
      printf '%02X%02X%02X%02X' "$((lo & 255))" "$((lo >> 8))" "$((hi & 255))" "$((hi >> 8))"
    else
      printf '%04X%04X' "$hi" "$lo"
    fi
  done
  printf '\n'
}

# tcp_listen_keys <address>: the local addresses (`<hex ip>:<hex port>`)
# /proc/net/tcp{,6} shows for a socket listening at <address>: an IPv4
# host as written; `[<IPv6>]` (bracketed, any address [ipv6_proc_hex]
# reads) as written, an IPv4-mapped one (`[::ffff:a.b.c.d]`) also as that
# IPv4 address (a Go front listens there with an IPv4 socket); `0.0.0.0`
# as 0.0.0.0 or the dual-stack `[::]`; an empty host (`:port`, a bare
# port) as those or 127.0.0.1 (a Go front takes it for every interface,
# jev-relay for loopback); `localhost` as either loopback.
# Fails on an address it cannot read (an unbracketed IPv6 host, a zone, a
# name).
tcp_listen_keys() {
  local addr=$1 host port ph h4 h6 v6any=00000000000000000000000000000000 v6lo bracketed=0
  case $addr in
  "["*"]:"*)
    host=${addr%%]:*}
    host=${host#\[}
    port=${addr##*]:}
    bracketed=1
    ;;
  *:*)
    host=${addr%:*}
    port=${addr##*:}
    case $host in *:* | *"["* | *"]"*) return 1 ;; esac
    ;;
  *)
    host=""
    port=$addr
    ;;
  esac
  [[ $port =~ ^[0-9]{1,5}$ ]] && [ "$((10#$port))" -ge 1 ] && [ "$((10#$port))" -le 65535 ] || return 1
  ph=$(printf '%04X' "$((10#$port))")
  if [ "$bracketed" = 1 ]; then
    h6=$(ipv6_proc_hex "$host") || return 1
    if little_endian; then
      case $h6 in 0000000000000000FFFF0000*) h4=${h6:24:8} ;; *) h4="" ;; esac
    else
      case $h6 in 00000000000000000000FFFF*) h4=${h6:24:8} ;; *) h4="" ;; esac
    fi
    printf '%s\n' "$h6:$ph${h4:+ $h4:$ph}"
    return 0
  fi
  if little_endian; then
    v6lo=00000000000000000000000001000000
  else
    v6lo=00000000000000000000000000000001
  fi
  case $host in
  0.0.0.0) printf '%s\n' "00000000:$ph $v6any:$ph" ;;
  "")
    h4=$(ipv4_proc_hex 127.0.0.1) || return 1
    printf '%s\n' "00000000:$ph $v6any:$ph $h4:$ph"
    ;;
  localhost)
    h4=$(ipv4_proc_hex 127.0.0.1) || return 1
    printf '%s\n' "$h4:$ph $v6lo:$ph"
    ;;
  *)
    h4=$(ipv4_proc_hex "$host") || return 1
    printf '%s\n' "$h4:$ph"
    ;;
  esac
}

# pid_socket_inodes <pid>: the inode of each socket process <pid> holds open
# (`socket:[<inode>]` in /proc/<pid>/fd); fails when that is unreadable.
pid_socket_inodes() {
  local fd link
  [ -d "/proc/$1/fd" ] && [ -r "/proc/$1/fd" ] && [ -x "/proc/$1/fd" ] || return 1
  for fd in "/proc/$1/fd"/*; do
    link=$(readlink "$fd" 2>/dev/null) || continue
    case $link in
    "socket:["*"]")
      link=${link#socket:\[}
      printf '%s\n' "${link%\]}"
      ;;
    esac
  done
}

# pid_listens_tcp <pid> <address>: whether process <pid> holds a TCP socket
# listening (`0A`) at <address> ([tcp_listen_keys]); fails closed when
# /proc cannot tell.
pid_listens_tcp() {
  local keys inodes files=(/proc/net/tcp)
  keys=$(tcp_listen_keys "$2") || return 1
  [ -r /proc/net/tcp ] || return 1
  [ ! -r /proc/net/tcp6 ] || files+=(/proc/net/tcp6)
  inodes=$(pid_socket_inodes "$1") || return 1
  [ -n "$inodes" ] || return 1
  # shellcheck disable=SC2086 # inode numbers, split on purpose
  awk -v keys=" $keys " -v inodes=" $(printf '%s ' $inodes)" '
    FNR > 1 && $4 == "0A" && index(keys, " " $2 " ") && index(inodes, " " $10 " ") { found = 1 }
    END { exit !found }' "${files[@]}"
}

# pid_listens_uds <pid> <socket>: whether process <pid> holds the stream
# socket listening at <socket> (a socket, not a symlink to one), asked
# without connecting where the kernel can tell ([uds_owner_diag]): the
# listening socket <pid> holds must be the very file the path names now, by
# its inode, whatever name it was bound at. So the core's socket, bound at a
# temporary name and hard-linked into place, counts; a socket systemd bound
# at the path and passed to the unit counts (its main process holds it);
# another process's socket at the path does not, nor one <pid> bound there
# that was since unlinked and replaced. Without python3 it fails closed.
pid_listens_uds() {
  [ -S "$2" ] && [ ! -L "$2" ] && command -v python3 >/dev/null 2>&1 || return 1
  uds_owner_diag "$1" "$2"
}

# uds_owner_diag <pid> <socket>: 0 when the kernel's socket table
# (NETLINK_SOCK_DIAG, unix_diag with UDIAG_SHOW_VFS) has a listening stream
# socket that <pid> holds (`socket:[<inode>]` in /proc/<pid>/fd) and whose
# bound file is <socket>'s (inode, and the device of its filesystem's
# superblock: `major<<20 | minor` of its st_dev, or of its mount in
# /proc/self/mountinfo where a btrfs subvolume reports another). Where
# unix_diag cannot be asked (EPROTONOSUPPORT, EPERM, ENOENT and the like):
# 0 when <pid> holds a listening stream socket at all (/proc/net/unix) and
# the listener at <socket>, connected to with a 1s timeout, says <pid>
# called listen() (SO_PEERCRED); so a socket systemd bound and passed,
# whose listener is systemd, fails there. 1 in every other case, and on
# any error: a socket's bound name in /proc/net/unix is never asked, since
# it outlives an unlink and a replacement.
uds_owner_diag() {
  python3 -I - "$1" "$2" <<'PY'
import errno, os, re, socket, stat, struct, sys

UNAVAILABLE = {errno.EPROTONOSUPPORT, errno.EPERM, errno.ENOENT, errno.EAFNOSUPPORT, errno.EACCES, errno.EOPNOTSUPP}


def kernel_dev(major, minor):
    return (major << 20) | minor


def held_sockets(pid):
    held = set()
    fds = "/proc/%d/fd" % pid
    for name in os.listdir(fds):
        try:
            link = os.readlink(fds + "/" + name)
        except OSError:
            continue
        if link.startswith("socket:[") and link.endswith("]"):
            held.add(int(link[8:-1]))
    return held


def mount_dev(path):
    real, best, best_len = os.path.realpath(os.path.dirname(path) or "."), None, -1
    with open("/proc/self/mountinfo") as f:
        for line in f:
            fields = line.split()
            point = re.sub(r"\\([0-7]{3})", lambda m: chr(int(m.group(1), 8)), fields[4])
            if (real == point or real.startswith(point.rstrip("/") + "/")) and len(point) >= best_len:
                best, best_len = fields[2], len(point)
    if best is None:
        return None
    major, minor = best.split(":")
    return kernel_dev(int(major), int(minor))


def owned_by_diag(held, ino, devs):
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW | socket.SOCK_CLOEXEC, 4) as s:
        s.settimeout(2)
        # unix_diag_req: AF_UNIX, every state, UDIAG_SHOW_VFS.
        req = struct.pack("=BBHIIIII", socket.AF_UNIX, 0, 0, 0xFFFFFFFF, 0, 0x02, 0, 0)
        # SOCK_DIAG_BY_FAMILY, NLM_F_REQUEST | NLM_F_DUMP.
        s.sendto(struct.pack("=IHHII", 16 + len(req), 20, 0x301, 1, 0) + req, (0, 0))
        found = False
        while True:
            data = s.recv(1 << 17)
            if not data:
                raise ValueError("netlink: no answer")
            off = 0
            while off + 16 <= len(data):
                length, kind = struct.unpack_from("=IH", data, off)
                if length < 16 or off + length > len(data):
                    raise ValueError("netlink: bad message")
                if kind == 3:  # NLMSG_DONE
                    return found
                if kind == 2:  # NLMSG_ERROR
                    err = -struct.unpack_from("=i", data, off + 16)[0]
                    raise OSError(err, os.strerror(err))
                if kind == 20 and length >= 32:
                    _, utype, ustate, _, uino = struct.unpack_from("=BBBBI", data, off + 16)
                    at = off + 32
                    while at + 4 <= off + length:
                        alen, atype = struct.unpack_from("=HH", data, at)
                        if alen < 4:
                            break
                        # UNIX_DIAG_VFS of a SOCK_STREAM socket in TCP_LISTEN.
                        if atype == 1 and alen >= 12 and utype == 1 and ustate == 10 and uino in held:
                            vino, vdev = struct.unpack_from("=II", data, at + 4)
                            found = found or (vino == ino & 0xFFFFFFFF and vdev in devs)
                        at += (alen + 3) & ~3
                off += (length + 3) & ~3


def listens_at_all(held):
    with open("/proc/net/unix") as f:
        next(f)
        for line in f:
            x = line.split()
            if len(x) >= 7 and x[4] == "0001" and x[5] == "01" and int(x[3], 16) & 0x10000 and int(x[6]) in held:
                return True
    return False


def peer_pid(path):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM | socket.SOCK_CLOEXEC) as c:
        c.settimeout(1)
        c.connect(path)
        return struct.unpack("=iII", c.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[0]


def main():
    pid, path = int(sys.argv[1]), sys.argv[2]
    st = os.lstat(path)
    held = held_sockets(pid)
    if not stat.S_ISSOCK(st.st_mode) or not held:
        return 1
    devs = {kernel_dev(os.major(st.st_dev), os.minor(st.st_dev))}
    try:
        dev = mount_dev(path)
    except (OSError, ValueError, IndexError):
        dev = None
    if dev is not None:
        devs.add(dev)
    try:
        return 0 if owned_by_diag(held, st.st_ino, devs) else 1
    except OSError as e:
        if e.errno not in UNAVAILABLE:
            return 1
    try:
        return 0 if listens_at_all(held) and peer_pid(path) == pid else 1
    except (OSError, ValueError, StopIteration, struct.error):
        return 1


try:
    code = main()
except BaseException:
    code = 1
sys.exit(code)
PY
}

# wait_for_unit_ready <unit> <timeout> http <address> <path> [<code>] | uds
# <socket> <path>: wait at most <timeout> seconds for <unit> itself to
# serve. systemd says it is active and running, with a main process; that
# process holds a socket listening at the endpoint (/proc), so another
# process answering on the port, or a socket file someone else bound, does
# not count, nor does a front still retrying its bind; the endpoint answers
# (any HTTP status, <code> alone, or a success over the socket), given the
# time left, at most 2s; and after the answer the same main process still
# runs and still listens. A unit failed, inactive, deactivating, not found
# or masked fails at once: it exited (78 and 243 do not restart it), and
# asking could start it again through its socket. Anything else
# (activating, reloading, not listening yet) is waited for.
wait_for_unit_ready() {
  local unit=$1 timeout_secs=$2 kind=$3 where=$4 path=$5 code=${6-} probe_max=2 deadline left url=""
  local load active sub pid active2 sub2 pid2
  if ! command -v curl >/dev/null 2>&1; then
    printf 'deploy: checking that %s serves needs curl\n' "$unit" >&2
    return 1
  fi
  [ "$kind" = uds ] || url=$(loopback_http_url "$where" "$path")
  deadline=$((SECONDS + timeout_secs))
  while :; do
    read -r load active sub pid <<<"$(unit_runtime_state "$unit")" || return 1
    [ -n "$load" ] || return 1
    case "$load $active" in
    "not-found "* | "masked "* | *" failed" | *" inactive" | *" deactivating")
      printf 'deploy: %s is %s (%s), not serving (systemctl --user status %s)\n' "$unit" "$active" "$load" "$unit" >&2
      return 1
      ;;
    esac
    if [ "$active $sub" = "active running" ] && [[ $pid =~ ^[1-9][0-9]*$ ]] &&
      unit_pid_listens "$kind" "$pid" "$where"; then
      left=$((deadline - SECONDS))
      [ "$left" -le "$probe_max" ] || left=$probe_max
      if [ "$left" -gt 0 ] && front_answers "$kind" "$where" "$path" "$url" "$code" "$left"; then
        read -r _ active2 sub2 pid2 <<<"$(unit_runtime_state "$unit")" || return 1
        if [ "$active2 $sub2 $pid2" = "active running $pid" ] && unit_pid_listens "$kind" "$pid" "$where"; then
          say "$unit serves at $where (main process $pid)"
          return 0
        fi
      fi
    fi
    if [ "$((deadline - SECONDS))" -le 0 ]; then
      printf 'deploy: %s did not serve at %s within %ss (systemctl --user status %s)\n' "$unit" "$where" "$timeout_secs" "$unit" >&2
      return 1
    fi
    sleep 0.2
  done
}

# unit_pid_listens http|uds <pid> <address|socket>
unit_pid_listens() {
  case $1 in
  http) pid_listens_tcp "$2" "$3" ;;
  *) pid_listens_uds "$2" "$3" ;;
  esac
}

# front_answers http|uds <address|socket> <path> <url> <code> <max-time>
front_answers() {
  case $1 in
  http) http_front_answers "$4" "$6" "$5" ;;
  *) uds_front_answers "$2" "$3" "$6" ;;
  esac
}

# wait_for_unit_http_ready <unit> <address> <path> <timeout> [<code>]
wait_for_unit_http_ready() { wait_for_unit_ready "$1" "$4" http "$2" "$3" "${5-}"; }
# wait_for_unit_uds_ready <unit> <socket> <path> <timeout>
wait_for_unit_uds_ready() { wait_for_unit_ready "$1" "$4" uds "$2" "$3"; }

# What systemd says of unit `$1`: `<LoadState> <ActiveState>` (`not-found
# inactive` for a unit that was never installed). Fails when systemd cannot
# be asked.
unit_state() {
  local load active
  load=$(systemctl --user show --property=LoadState --value "$1") || return 1
  active=$(systemctl --user show --property=ActiveState --value "$1") || return 1
  printf '%s %s\n' "${load:-not-found}" "${active:-inactive}"
}

# Whether unit `$1` runs in any way: active, activating, deactivating or
# reloading (`is-active` says yes to the first alone). One systemd cannot be
# asked about counts as running.
unit_running() {
  local state
  state=$(unit_state "$1") || return 0
  case $state in
  *" inactive" | *" failed") return 1 ;;
  *) return 0 ;;
  esac
}

# Stop the units named, the ways systemd has to start one front (its
# `.path` credential watcher, its `.socket`, its `.service`), in one call
# (README.md, "Socket activation"), whatever state each is in: stopped
# apart, or one left out because it was sampled inactive, a connection
# queued on the socket or a credential written meanwhile would start (or
# finish starting) the service again. A unit is left out only when systemd
# has never heard of it and runs nothing under its name: the socket and
# path units are optional, installed by hand. A unit systemd cannot be
# asked about is named, so the stop says what is wrong.
stop_together() {
  local unit state units=() absent=() masked=()
  for unit in "$@"; do
    if ! state=$(unit_state "$unit"); then
      units+=("$unit")
      continue
    fi
    case $state in
    "not-found inactive" | "not-found failed") absent+=("$unit") ;;
    "masked inactive" | "masked failed") masked+=("$unit") ;;
    *) units+=("$unit") ;;
    esac
  done
  [ "${#absent[@]}" -eq 0 ] || say "not installed, nothing to stop: ${absent[*]}"
  [ "${#masked[@]}" -eq 0 ] || say "masked and not running, nothing to stop: ${masked[*]}"
  [ "${#units[@]}" -gt 0 ] || return 0
  say "stopping ${units[*]}"
  systemctl --user stop "${units[@]}"
}

# Restart the optional unit `$1` (a credential watcher) where it is in use:
# one never installed, or masked by the owner, is skipped and said. A
# restart that fails otherwise, or systemd that cannot be asked, fails.
restart_if_installed() {
  local state
  state=$(unit_state "$1") || return
  case $state in
  "not-found inactive" | "not-found failed")
    say "$1 is not installed (not restarted)"
    return 0
    ;;
  "masked "*)
    say "$1 is masked (not restarted)"
    return 0
    ;;
  esac
  say "restarting $1"
  systemctl --user restart "$1"
}

# The pending rollback (go-uds -> legacy): written before the first unit a
# switch stops (a cutover's first legacy front, a rollback's first Phase 2
# unit) and removed only once the fronts of the mode switched to serve, so
# a switch that fails between the two is finished by a legacy deploy, even
# though Phase 2 is stopped by then.
phase2_rollback_marker() {
  printf '%s/phase2-rollback.pending\n' "$live"
}

write_phase2_rollback_marker() {
  local marker
  marker=$(phase2_rollback_marker)
  mkdir -p "$live" || return
  : >"$marker" || return
  say "phase2 rollback pending until the legacy fronts serve again ($marker)"
}

# R18 P1: the single Phase-2-active predicate, sampled EXACTLY ONCE by
# stop_phase2_units_if_active at the top of the stop sequence. restart_legacy
# no longer gates address pre-resolution on this predicate: the serve/gw/jev
# readiness addresses are always resolved BEFORE any stop (see restart_legacy),
# so a fail-closed EnvironmentFile still aborts the deploy with zero stops
# whether or not Phase 2 looks active. True when the rollback marker is present
# OR any of the seven Phase 2 units is running (unit_running fails open when
# systemd cannot be asked, matching the stop path).
phase2_rollback_needed() {
  local u
  if [ -f "$(phase2_rollback_marker)" ]; then
    return 0
  fi
  for u in spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service \
    spawn-node-gw.service spawn-node-out.service spawn-core.socket spawn-core.service; do
    if unit_running "$u"; then
      return 0
    fi
  done
  return 1
}

phase2_stopped=0
stop_phase2_units_if_active() {
  local u
  phase2_stopped=0
  # R18 P1 (closes the sole R17 Codex High CR P1): the predicate is sampled
  # EXACTLY ONCE here, with no preflight argument carried in from
  # restart_legacy. When it is true the marker is written before any stop.
  # Critically, the grouped edge trio and core pair below are ALWAYS issued,
  # even when this sample is false (phase2_stopped stays 0): a Phase 2 unit
  # (notably the Go edge socket/path racing the legacy restart to claim
  # 127.0.0.1:8787) can activate in the window after the sample, and the
  # grouped stop is the only thing that tears the socket/path down together
  # with its service. stop_together filters absent/masked units itself, so a
  # false sample on a host with no Phase 2 installed produces no systemctl
  # stop invocation at all.
  if phase2_rollback_needed; then
    phase2_stopped=1
    # Each step returns its failure itself: no unit is stopped unless the
    # marker is written, whether or not errexit holds where this is called.
    write_phase2_rollback_marker || return
  fi
  # The Go edge with its credential watcher: an installed
  # spawn-node-edge.path would start it again when Keep writes the token.
  stop_together spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service || return
  for u in spawn-node-gw.service spawn-node-out.service; do
    if unit_running "$u"; then
      # R18 race latch: a gw/out unit running NOW while the single predicate
      # sample was false means Phase 2 activated mid-stop. Latch and write the
      # marker before stopping it so restart_legacy still runs the legacy
      # rollback units and clears the marker afterwards.
      if [ "$phase2_stopped" != 1 ]; then
        phase2_stopped=1
        write_phase2_rollback_marker || return
      fi
      say "stopping running Phase 2 unit $u before legacy restart"
      systemctl --user stop "$u" || return
    fi
  done
  # The core with its socket: an enabled spawn-core.socket would start the
  # core again this rollback stops.
  stop_together spawn-core.socket spawn-core.service || return
}

# The legacy fronts a rollback brings back, each one serving before the
# next is started: spawn-serve (restarted by restart_legacy) answers HTTP,
# then each service restarted here does, unless it is not installed (5);
# any other failure, a masked service's included, fails the deploy. Then
# each optional credential watcher is restarted where it is in use
# (restart_if_installed).
restart_legacy_rollback_units() {
  # R15 P1-1: every read_unit_env_setting call appends `|| return`, so a
  # fail-closed rc1 from a unit EnvironmentFile (unreadable/FIFO/corrupt)
  # propagates out of this restart step under `set +e -u` as well as
  # errexit; the caller's on_exit trap still runs release_hold +
  # record_finished.
  # R16 P1-1: restart_legacy resolves all three readiness addresses BEFORE
  # stopping the serving fronts and passes them positionally; the values are
  # used directly with no TOCTOU re-read.
  # R17 P1: the late in-function reads are confined STRICTLY to the zero-arg
  # caller (the R15-2 teeth and any direct external call). A pre-resolved
  # call ($# -gt 0, from restart_legacy after the single preflight decision)
  # NEVER performs a late file read after Phase 2 is stopped; if any
  # expected address is empty it fails closed with return 1 instead of
  # re-sampling a file that may now be mid-switch. The gw/jev empty checks
  # stay inside the rc=0 branch exactly as before so an uninstalled unit
  # (rc=5) never triggers either a read or the empty-address failure.
  local pre_resolved=0 serve_addr="" gw_addr="" jev_addr="" rc
  if [ "$#" -gt 0 ]; then
    pre_resolved=1
    serve_addr=${1-}
    gw_addr=${2-}
    jev_addr=${3-}
  fi
  if [ "$pre_resolved" -eq 0 ]; then
    read_unit_env_setting spawn-serve.service "$live/spawn.env" SPAWN_SERVE_ADDRESS 127.0.0.1:8787 serve_addr || return
  elif [ -z "$serve_addr" ]; then
    return 1
  fi
  wait_for_unit_http_ready spawn-serve.service "$serve_addr" / "$core_sock_timeout_secs" || return
  rc=0
  systemctl --user restart spawn-node-gateway.service || rc=$?
  case $rc in
  0)
    say "restarted legacy unit spawn-node-gateway.service"
    if [ "$pre_resolved" -eq 0 ]; then
      read_unit_env_setting spawn-node-gateway.service "$HOME/.config/spawn/node-gateway.env" \
        SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr || return
    elif [ -z "$gw_addr" ]; then
      return 1
    fi
    wait_for_unit_http_ready spawn-node-gateway.service "$gw_addr" / "$core_sock_timeout_secs" || return
    ;;
  5) say "legacy unit spawn-node-gateway.service is not installed (skipped on rollback)" ;;
  *) return "$rc" ;;
  esac
  rc=0
  systemctl --user restart spawn-jev-relay.service || rc=$?
  case $rc in
  0)
    say "restarted legacy unit spawn-jev-relay.service"
    if [ "$pre_resolved" -eq 0 ]; then
      read_unit_env_setting spawn-jev-relay.service "" JEV_RELAY_ADDRESS 127.0.0.1:8790 jev_addr || return
    elif [ -z "$jev_addr" ]; then
      return 1
    fi
    wait_for_unit_http_ready spawn-jev-relay.service "$jev_addr" /healthz "$core_sock_timeout_secs" 200 || return
    ;;
  5) say "legacy unit spawn-jev-relay.service is not installed (skipped on rollback)" ;;
  *) return "$rc" ;;
  esac
  restart_if_installed spawn-node-gateway.path || return
  restart_if_installed spawn-jev-relay.path || return
}

restart_legacy() {
  # R18 P1 (closes the sole R17 Codex High CR P1): resolve every rollback
  # readiness address UNCONDITIONALLY, BEFORE any Phase 2 stop and with no
  # predicate gate. If any EnvironmentFile is unreadable/FIFO/
  # corrupt (or systemd cannot report a unit state), this returns 1 with ZERO
  # Phase 2 units stopped, the rollback marker not written and spawn-loop/
  # spawn-integrate/spawn-serve untouched. The two not-found states for the
  # optional gateway/jev units skip their reads: their rollback restart is a
  # no-op (rc=5) and there is no address to resolve. The resolved values are
  # passed positionally to restart_legacy_rollback_units, whose R17
  # pre_resolved latch then guarantees no late file reads after the stops.
  local serve_addr="" gw_addr="" jev_addr="" gw_state="" jev_state=""
  read_unit_env_setting spawn-serve.service "$live/spawn.env" SPAWN_SERVE_ADDRESS 127.0.0.1:8787 serve_addr || return
  gw_state=$(unit_state spawn-node-gateway.service) || return
  if [ "$gw_state" != "not-found inactive" ] && [ "$gw_state" != "not-found failed" ]; then
    read_unit_env_setting spawn-node-gateway.service "$HOME/.config/spawn/node-gateway.env" \
      SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr || return
  fi
  jev_state=$(unit_state spawn-jev-relay.service) || return
  if [ "$jev_state" != "not-found inactive" ] && [ "$jev_state" != "not-found failed" ]; then
    read_unit_env_setting spawn-jev-relay.service "" JEV_RELAY_ADDRESS 127.0.0.1:8790 jev_addr || return
  fi
  # stop_phase2_units_if_active samples the predicate once itself and always
  # issues the grouped edge/core stops; phase2_stopped latches whether the
  # marker chain (and hence the legacy rollback units) is needed.
  stop_phase2_units_if_active || return
  systemctl --user restart spawn-loop spawn-integrate spawn-serve || return
  if [ "$phase2_stopped" = 1 ]; then
    restart_legacy_rollback_units "$serve_addr" "$gw_addr" "$jev_addr" || return
    rm -f "$(phase2_rollback_marker)" || return
  fi
}

# The cutover (legacy -> go-uds). Each step returns its failure itself (it
# may run where errexit does not hold): a step that fails stops the
# cutover there, with the rollback marker kept once a legacy front may be
# stopped, so the next legacy deploy brings the legacy fronts back.
restart_go_uds() {
  # R15 P1-1: the address out-vars start empty and both
  # read_unit_env_setting calls append `|| return`, so an unreadable/FIFO
  # unit EnvironmentFile fails the cutover step instead of probing the
  # default address against a front that may listen elsewhere.
  local runtime_dir core_sock out_sock edge_addr="" gw_addr=""
  sync_node_edge_env || return
  runtime_dir=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
  core_sock=${SPAWN_CORE_SOCK:-$runtime_dir/spawn/core.sock}
  # The unit's own --out-sock (%t/spawn/out.sock).
  out_sock=$runtime_dir/spawn/out.sock
  # R16 P1-1: resolve both Go-front readiness addresses BEFORE starting
  # spawn-core, writing the rollback marker or stopping any legacy front.
  # An unreadable/FIFO/corrupt EnvironmentFile therefore aborts the cutover
  # with zero serving fronts touched; the R15 reads sat after the Go-front
  # restart and the legacy stops, so a bad file only surfaced mid-cutover.
  read_unit_env_setting spawn-node-edge.service "$(node_edge_env_path)" SPAWN_SERVE_ADDRESS 127.0.0.1:8787 edge_addr || return
  read_unit_env_setting spawn-node-gw.service "$HOME/.config/spawn/node-gw.env" \
    SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr || return
  say "phase2 cutover: starting spawn-core.service and waiting for it to answer on $core_sock (timeout ${core_sock_timeout_secs}s)"
  systemctl --user restart spawn-core.service || return
  if ! wait_for_unit_uds_ready spawn-core.service "$core_sock" /ipc/v1/hello "$core_sock_timeout_secs"; then
    if [ "${stopped-0}" = 1 ]; then
      systemctl --user restart spawn-loop spawn-integrate ||
        printf 'deploy: warning: could not restart spawn-loop/spawn-integrate after core.sock timeout\n' >&2
      stopped=0
    fi
    die "phase2 cutover aborted: spawn-core did not answer on core.sock ($core_sock) within ${core_sock_timeout_secs}s; legacy units were left untouched"
  fi
  # From the first legacy front stopped until every Phase 2 front serves.
  write_phase2_rollback_marker || return
  # Each legacy front with every way systemd has to start it (README.md,
  # "Socket activation"): an active spawn-serve.socket or
  # spawn-node-gateway.socket keeps its port, and spawn-node-gateway.path
  # starts the gateway when Keep writes its URL, beside the Go fronts.
  stop_together spawn-serve.socket spawn-serve.service || return
  stop_together spawn-node-gateway.path spawn-node-gateway.socket spawn-node-gateway.service || return
  stop_together spawn-jev-relay.path spawn-jev-relay.service || return
  systemctl --user restart spawn-node-edge.service spawn-node-gw.service spawn-node-out.service || return
  # The Go edge's credential watcher, when installed, watches again (a
  # rollback stopped it).
  restart_if_installed spawn-node-edge.path || return
  systemctl --user restart spawn-loop spawn-integrate || return
  # Each Phase 2 front serving, not merely started. The edge/gw addresses
  # were resolved before any side effect (R16 P1-1), so the waits below use
  # the same pre-cutover values the unit EnvironmentFiles declared.
  wait_for_unit_uds_ready spawn-core.service "$core_sock" /ipc/v1/hello "$core_sock_timeout_secs" || return
  wait_for_unit_http_ready spawn-node-edge.service "$edge_addr" / "$core_sock_timeout_secs" || return
  wait_for_unit_http_ready spawn-node-gw.service "$gw_addr" / "$core_sock_timeout_secs" || return
  wait_for_unit_uds_ready spawn-node-out.service "$out_sock" /out/v1/health "$core_sock_timeout_secs" || return
  # Phase 2 serves: the rollback left pending is moot.
  rm -f "$(phase2_rollback_marker)" || return
}

restart() {
  case $edge_mode in
  legacy) restart_legacy ;;
  go-uds) restart_go_uds ;;
  *) die "invalid SPAWN_DEPLOY_EDGE_MODE '$edge_mode'" ;;
  esac
}

sync_units_for_deploy() {
  SPAWN_DEPLOY_EDGE_MODE="$edge_mode" bash "$repo/deploy/sync-units.sh" --apply "$1"
}

validate_edge_mode
if [ "${1-}" = --check-phase2-cutover ]; then
  shift
  [ $# -le 1 ] || die "usage: deploy/deploy.sh --check-phase2-cutover [<units-dir>]"
  check_phase2_cutover "${1-}" || exit 1
  exit 0
fi
if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  return 0
fi

# The drain's bound (header, "Draining"), checked before anything is done.
# Capped at 85800 so drain_secs + the 600 s landing-hold margin is exactly
# the Rust hold bound 86400 with no clipping: the hold TTL the deploy asks
# for must always be representable and must cover the whole wait.
[[ $drain_secs =~ ^[1-9][0-9]*$ ]] && [ "${#drain_secs}" -le 5 ] && [ "$drain_secs" -le 85800 ] ||
  die "SPAWN_DEPLOY_DRAIN_SECS must be a whole number of seconds from 1 to 85800 (drain plus the 600s hold margin must fit the 86400s hold cap), not '$drain_secs'; nothing was done, and an owner's hold on $missions stays held (deploy again, or: spawn mission release --source $missions)"
# The mirror's bound (header, "The mirror"), checked as early.
[[ $mirror_secs =~ ^[1-9][0-9]?$ ]] && [ "$mirror_secs" -le 60 ] ||
  die "SPAWN_DEPLOY_MIRROR_SECS must be a whole number of seconds from 1 to 60, not '$mirror_secs'; nothing was done, and an owner's hold on $missions stays held (deploy again, or: spawn mission release --source $missions)"

# One deploy at a time: two would share the export directory, the pending
# record and the services. The lock is released when this process exits.
[ -d "$live" ] || die "no live directory $live"
exec 9>>"$live/deploy.lock"
flock -n 9 || die "another deploy holds $live/deploy.lock"
locked=1
# The deploy's last error, for its deploy.finished (header, "How it ended").
last_error=""
die() {
  last_error=$*
  echo "$PROG: error: $*" >&2
  exit 1
}

# check_env_file <file>: the strict spawn.env parity gate, run at the deploy
# lock (before any work) and again at the top of hold_landings \u2014 exactly two
# call sites. Since R13 it is a thin wrapper over the SAME unified
# checked_env_python --check engine the --get/--dump/--exec paths use: one
# nonblocking FD with S_ISREG on that fd (a FIFO cannot block), the one
# validate_line grammar with LF-only line numbering, and exact
# `<file>:<number>: <why>` diagnostics that never contain a byte of the
# line (its name or value may be a secret). Open guards print `no <file>`
# (missing) or `<file> is not a regular file` (FIFO/dir/non-regular/
# unreadable). A refusal dies through `die` with the owner-hold sentence
# appended, so it comes before the exit handler's useful work and leaves an
# owner's hold held, and says so.
check_env_file() {
  local file=$1 err="" rc=0
  local hold="Nothing was done, and an owner's hold on $missions stays held (deploy again, or: spawn mission release --source $missions)"
  # R14 P1-2: capture BOTH the validator's stdout message and its exit
  # status. A normal refusal prints a precise guard/grammar message on stdout
  # and exits 1; a silent producer failure (crash, killed, stub) leaves err
  # empty and rc nonzero, so the fallback names the exit code instead of
  # claiming a content error. stderr is discarded (the engine never prints
  # file bytes; the wrapper's own message is the contract).
  err=$(checked_env_python --check "$file" 2>/dev/null) || rc=$?
  if [ "$rc" -ne 0 ] || [ -n "$err" ]; then
    die "${err:-could not validate $file (validator exited $rc)}. $hold"
  fi
}
check_env_file "$live/spawn.env"

# R13-1: the unified checked_env_python engine (--check/--get/--dump/--exec)
# is defined above, immediately before read_env_var_from_file, so all four
# env-file helpers share one parser/open/guard implementation. The former
# R12 copy of the engine that lived here was moved up and its duplicated
# definition removed; load_checked_env_file below consumes its --dump NUL
# stream and run_with_spawn_env its --exec path.

load_checked_env_file() {
  local _lce_file=$1
  local _lce_count _lce_end _lce_k _lce_value _lce_i _lce_j _lce_decl _lce_attrs
  local _lce_fd="" _lce_pid="" _lce_rc=0 _lce_read_ok=1
  local -a _lce_names=() _lce_values=()
  # R14 P2-2: a dynamic FD for the process substitution plus the producer
  # PID, so the loader waits for checked_env_python and requires BOTH the
  # NUL stream to parse completely (read-ok) AND the producer's exit status
  # to be 0. A silent/stubbed/nonzero --dump can no longer yield a partial
  # or empty export.
  # R15 P2-1: the open is guarded too — an FD-allocation/pipe failure under
  # a tight ulimit returns 1 cleanly (the startup caller latches
  # spawn_env_failed) instead of a bare failing exec killing the shell under
  # errexit. The outer exec has NO `2>/dev/null` (same stderr footgun as
  # the reader); only the producer's stderr is redirected.
  if ! exec {_lce_fd}< <(checked_env_python --dump "$_lce_file" 2>/dev/null); then
    return 1
  fi
  _lce_pid=$!
  {
    IFS= read -r -d '' _lce_count <&"$_lce_fd" || _lce_read_ok=0
    if [ "$_lce_read_ok" -eq 1 ] && [[ $_lce_count =~ ^[0-9]+$ ]]; then
      for ((_lce_j = 0; _lce_j < _lce_count; _lce_j++)); do
        IFS= read -r -d '' _lce_k <&"$_lce_fd" || { _lce_read_ok=0; break; }
        _lce_names[_lce_j]=$_lce_k
        IFS= read -r -d '' _lce_value <&"$_lce_fd" || { _lce_read_ok=0; break; }
        _lce_values[_lce_j]=$_lce_value
      done
    else
      _lce_read_ok=0
    fi
    if [ "$_lce_read_ok" -eq 1 ]; then
      IFS= read -r -d '' _lce_end <&"$_lce_fd" || _lce_read_ok=0
      [ "$_lce_end" = "END" ] || _lce_read_ok=0
    fi
  }
  # NB: same redirection-only-exec footgun as the reader close above: no
  # `2>/dev/null` here, or the startup loader shell loses stderr for good.
  exec {_lce_fd}>&- || true
  wait "$_lce_pid" 2>/dev/null || _lce_rc=$?
  if [ "$_lce_read_ok" -ne 1 ] || [ "$_lce_rc" -ne 0 ]; then
    return 1
  fi
  # Pre-flight BEFORE any export, two independent layers:
  #  (a) R14 P1-1 positive allowlist regex, identical to the Python
  #      resolve_deploy_pairs filter: ^SPAWN_[A-Z0-9_]+$ except the
  #      deploy-private SPAWN_CONTROLLER_PIN_PID, plus exactly
  #      PGPASSFILE/PGPORT/PGUSER/PGDATABASE. The --dump stream already
  #      contains only these; this rejects a tampered stream or engine
  #      regression before a single export. The old R13 uppercase+proxy
  #      policy and its denylist are gone: every other syntactically valid
  #      key is filtered in Python and never reaches this loop.
  #  (b) the exact `declare -p` attribute FIELD check (R13-1, closing CR
  #      R12 P1-1): only a plain scalar (`declare --`) or an exported scalar
  #      (`declare -x`) may be overwritten; `-i` (SPAWN_R14_INT-style
  #      integers), `-r` (readonly, e.g. UID), `-a`/`-A` (arrays), `-n`
  #      (namerefs) and any combined attribute are refused. A key that does
  #      not exist yet has an empty declaration and is accepted (the export
  #      creates it). Any refusal returns before the export loop, so no pair
  #      is partially applied.
  for _lce_k in "${_lce_names[@]}"; do
    case $_lce_k in _lce_*) return 1 ;; esac
    if [ "$_lce_k" = "SPAWN_CONTROLLER_PIN_PID" ]; then return 1; fi
    if [[ ! $_lce_k =~ ^SPAWN_[A-Z0-9_]+$ ]] &&
       [[ ! $_lce_k =~ ^(PGPASSFILE|PGPORT|PGUSER|PGDATABASE)$ ]]; then
      return 1
    fi
    _lce_decl=$(declare -p "$_lce_k" 2>/dev/null) || _lce_decl=""
    if [ -n "$_lce_decl" ]; then
      _lce_attrs=${_lce_decl#declare }
      _lce_attrs=${_lce_attrs%% *}
      case "$_lce_attrs" in
        -- | -x) ;;
        *) return 1 ;;
      esac
    fi
  done
  for ((_lce_i = 0; _lce_i < ${#_lce_names[@]}; _lce_i++)); do
    export -- "${_lce_names[_lce_i]}=${_lce_values[_lce_i]}" 2>/dev/null || return 1
  done
  return 0
}

run_with_spawn_env() {
  if [ "${spawn_env_loaded-0}" = 1 ]; then
    "$@"
  elif [ "${spawn_env_failed-0}" = 1 ]; then
    # R13-1 P1-4: the authoritative startup load was rejected (or died). The
    # EXIT trap still runs record_finished/release_hold; those calls must NOT
    # re-open and re-evaluate spawn.env through --exec (which could run a
    # child against a file the startup gate already refused). Fail the call
    # immediately; record_finished logs that the ending could not be recorded
    # and on_exit continues best-effort.
    return 1
  else
    checked_env_python --exec "$live/spawn.env" -- "$@"
  fi
}

# binary_supports_hold_cas <path>: the binary speaks the R4 hold CAS flags
# (`mission hold --if-unheld | --expect-hold <id>`, `mission release
# --expect-hold <id>`). BOTH hold-side markers must be present in the same
# binary (the release flag ships with the same build). The capability is
# read from the binary's own help/usage text, never probed by running it.
binary_supports_hold_cas() {
  local bin=$1
  [ -x "$bin" ] || return 1
  LC_ALL=C grep -aqF -- '--expect-hold' "$bin" 2>/dev/null &&
    LC_ALL=C grep -aqF -- '--if-unheld' "$bin" 2>/dev/null
}

# hold_bin: the binary every landing-hold mutation in this deploy uses. The
# live binary is the previous install and may predate CAS (the first
# rollout of the R4 build); the freshly built `spawn.staged` is copied
# before hold_landings runs and is the new build, so the staged binary is
# used whenever the live one cannot do CAS. Prints the path; returns 1 when
# neither binary is CAS-capable. There is deliberately NO unconditional
# hold/release path left: callers fail closed.
hold_bin() {
  if binary_supports_hold_cas "$live/bin/spawn"; then
    printf '%s' "$live/bin/spawn"
    return 0
  fi
  if binary_supports_hold_cas "$live/bin/spawn.staged"; then
    printf '%s' "$live/bin/spawn.staged"
    return 0
  fi
  return 1
}

# hold_cas_or_die: resolve the CAS-capable hold binary at the top of
# hold_landings. The refusal phrase is the R4 contract: no CAS binary means
# the deploy dies before any hold mutation and before the integrator stops.
hold_cas_or_die() {
  HOLD_BIN=$(hold_bin 2>/dev/null) ||
    die "cannot manage landing holds atomically: neither $live/bin/spawn nor $live/bin/spawn.staged supports --expect-hold and --if-unheld; the integrator and any hold are untouched"
}

# stage_pending_cas_binary: R5-3 — the pending-completion block at the top of
# a deploy can find $pending from an earlier interrupted rollout whose live
# binary is still the PRE-CAS install (the first rollout of the CAS build)
# and whose $live/bin/spawn.staged no longer exists (the prior run's exit
# trap removed it after release_hold, or the run was killed before the main
# build copied it). Completing that pending still has to take/renew/release
# landing holds through a CAS-capable binary (hold_landings now ->
# hold_cas_or_die), so build a CAS-capable spawn into spawn.staged.
#
# R6-1: that shim is built from the CHECKED-OUT HEAD (`stage_head`), NOT from
# the pending file's `$pending_head`. The staged binary only manages the hold
# CAS while the pending bookkeeping completes; the main deploy later in this
# same run builds and installs the checked-out HEAD for real. A pending file
# left by an interrupted PRE-CAS deploy can name a head older than the CAS
# flags (the flags landed in 32fa3f941; e.g. 5580b267b / 5bef18b30), and
# archiving that head produced a spawn without --if-unheld/--expect-hold, so
# the binary_supports_hold_cas check died and pending recovery could never
# finish. The two 40-hex pending fields are still validated (complete_pending
# reads them) and the clean-tracked-tree die is kept. The caller invokes this
# only when hold_bin cannot resolve a CAS binary, immediately before
# `hold_landings now`.
#
# The sandbox registration (sandbox_rw/sandbox_env append to GLOBAL arrays in
# scripts/sandbox.sh) and the sandbox_run happen in a SUBSHELL so the pending
# build's bind/env pairs never accumulate into the main deploy build's
# sandbox invocation later in this process. The sandbox_run line is indented
# on purpose: deploy/test-deploy.sh pins the column-0 `sandbox_run "$export_dir`
# call count at two (the main release build and the web build).
stage_pending_cas_binary() {
  local pending_from pending_head stage_head stage_short
  read -r pending_from pending_head <"$pending" ||
    die "$pending does not hold two commits; read it and remove it by hand"
  [[ $pending_from =~ ^[0-9a-f]{40}$ && $pending_head =~ ^[0-9a-f]{40}$ ]] ||
    die "$pending does not hold two full 40-hex commits; read it and remove it by hand"
  [ -z "$(git status --porcelain --untracked-files=no)" ] ||
    die "the tree has uncommitted changes; stage or stash them before completing the pending deploy of $pending_head"
  stage_head=$(git rev-parse HEAD) ||
    die "cannot resolve the checked-out HEAD for the pending CAS binary; run deploy.sh from a git checkout"
  stage_short=$(git rev-parse --short=12 "$stage_head") ||
    die "cannot abbreviate the checked-out HEAD $stage_head for the pending CAS binary"
  say "staging a CAS-capable spawn binary from the checked-out HEAD $stage_head ($stage_short) to complete the pending deploy named $pending_head"
  rm -rf "$export_dir"
  mkdir -m 700 "$export_dir"
  git archive "$stage_head" | tar -x -m -C "$export_dir" ||
    die "could not archive the checked-out HEAD $stage_head into $export_dir"
  # Host fetch (the sandbox unshares the network and forces offline cargo).
  ( cd "$export_dir" && cargo fetch --locked -q )
  (
    sandbox_rw "$export_dir" "$target"
    sandbox_env CARGO_TARGET_DIR "$target"
    sandbox_env SPAWN_BUILD_SHA "$stage_short"
    sandbox_run "$export_dir" cargo build --release -q
  )
  cp "$target/release/spawn" "$live/bin/spawn.staged"
  chmod 0755 "$live/bin/spawn.staged"
  rm -rf "$export_dir"
  if ! binary_supports_hold_cas "$live/bin/spawn.staged"; then
    die "the pending recovery build of checked-out HEAD $stage_head produced a spawn without the hold CAS flags; the pending deploy is untouched"
  fi
  say "pending CAS binary staged at $live/bin/spawn.staged (build $stage_short from HEAD $stage_head; pending names $pending_head)"
}

# mission_holds_json: print `spawn mission list` JSON with the live
# environment sourced. Reads are safe on either binary: use the resolved
# CAS-capable hold binary when one exists (the first-rollout staged build
# can read the same store), otherwise the live binary. Returns the spawn
# command's status; callers decide fail-closed (hold_landings) vs tolerant
# (the exit trap).
mission_holds_json() {
  local bin
  bin=$(hold_bin 2>/dev/null) || bin="$live/bin/spawn"
  # R10-1: reuse the startup-validated environment (or the fail-closed
  # re-check/source subshell on a pre-startup exit) instead of re-sourcing
  # the mutable spawn.env on every list call, including the EXIT trap.
  run_with_spawn_env "$bin" mission list 2>/dev/null
}

# release_owned_hold <hold-id>: release ONLY the exact hold id this deploy
# owns, always carrying --expect-hold <id>, so a newer hold that replaced
# ours is never deleted; the CAS mismatch envelope names it in
# skipped_active_hold. The CAS-capable binary is resolved the same way as
# hold_landings (live first, then the staged new build). With no
# CAS-capable binary there is NO unconditional release: return 1 with a
# clear message and let release_hold say the hold expires on its own.
# Echoes the combined output; returns the command's exit status.
release_owned_hold() {
  local target=$1 hbin
  hbin=$(hold_bin 2>/dev/null) || {
    printf 'deploy: no CAS-capable spawn binary (neither %s/bin/spawn nor %s/bin/spawn.staged supports --expect-hold and --if-unheld); refusing an unconditional release of hold %s on %s; it expires on its own, or: spawn mission release --source %s --expect-hold %s\n' \
      "$live" "$live" "$target" "$missions" "$missions" "$target" >&2
    return 1
  }
  # R10-1: the exact-id CAS release runs with the startup-validated
  # environment; the trap must never re-source a mid-build poisoned file.
  run_with_spawn_env "$hbin" mission release --source "$missions" --expect-hold "$target" 2>&1
}

# release_hold: end the hold this deploy owns on every exit path. The exact
# owned id (deploy_hold_id) is released with a CAS expectation; when the
# CAS answer says a newer hold replaced ours (skipped_active_hold), that
# newer hold is logged and left intact. Case 2 records the owner-gate id
# before its renewal, so a failed renewal still releases that exact id. When
# the exit trap fires before hold_landings ran (hold_landings_ran=0), inspect
# once and release ONLY an "owner gate " hold by its exact CAS id, reporting
# the released / skipped / already-gone outcome three ways; a pre-existing
# manual operator hold (any other reason) is never released by a deploy that
# did not take ownership. Never fails the deploy: a release that cannot run
# is said, and the hold then expires on its own.
release_hold() {
  local released hold waiting skipped
  if [ -n "${deploy_hold_id-}" ]; then
    if released=$(release_owned_hold "$deploy_hold_id"); then
      hold=$(printf '%s' "$released" | jq -r '.released // empty' 2>/dev/null) || hold=""
      skipped=$(printf '%s' "$released" | jq -r '.skipped_active_hold // empty' 2>/dev/null) || skipped=""
      if [ -n "$skipped" ] && [ "$skipped" != "$deploy_hold_id" ]; then
        say "our hold $deploy_hold_id was replaced by a newer hold $skipped on $missions; the newer hold is left intact (it expires on its own)"
      elif [ -n "$hold" ]; then
        waiting=$(printf '%s' "$released" | jq -c '.waiting' 2>/dev/null || echo '?')
        say "released the owner's hold $hold on $missions (tasks waiting behind it: $waiting)"
      else
        say "the owner's hold $deploy_hold_id on $missions was already gone (the release recorded nothing)"
      fi
    else
      printf 'deploy: could not release the owner'\''s hold %s on %s (%s); it expires on its own, or: spawn mission release --source %s --expect-hold %s\n' \
        "$deploy_hold_id" "$missions" "$(printf '%s' "$released" | head -c 300 | tr '\n' ' ')" "$missions" "$deploy_hold_id" >&2
    fi
    return 0
  fi
  if [ "${hold_landings_ran-0}" = 0 ]; then
    local holds
    holds=$(mission_holds_json) || holds=""
    early_id=$(printf '%s' "$holds" | jq -r --arg s "$missions" '[.holds[]? | select(.source == $s)] | first | .hold // empty' 2>/dev/null) || early_id=""
    early_reason=$(printf '%s' "$holds" | jq -r --arg s "$missions" '[.holds[]? | select(.source == $s)] | first | .reason // ""' 2>/dev/null) || early_reason=""
    if [ -n "$early_id" ] && [[ $early_reason == "owner gate "* ]]; then
      if released=$(release_owned_hold "$early_id"); then
        hold=$(printf '%s' "$released" | jq -r '.released // empty' 2>/dev/null) || hold=""
        skipped=$(printf '%s' "$released" | jq -r '.skipped_active_hold // empty' 2>/dev/null) || skipped=""
        if [ -n "$skipped" ] && [ "$skipped" != "$early_id" ]; then
          say "the pre-existing owner-gate hold $early_id on $missions was replaced by a newer hold $skipped; the newer hold is left intact (it expires on its own)"
        elif [ -n "$hold" ]; then
          waiting=$(printf '%s' "$released" | jq -c '.waiting' 2>/dev/null || echo '?')
          say "released the pre-existing owner-gate hold $hold on $missions (tasks waiting behind it: $waiting)"
        else
          say "the pre-existing owner-gate hold $early_id on $missions was already gone (the release recorded nothing)"
        fi
      else
        printf 'deploy: could not release the owner-gate hold %s on %s (%s); it expires on its own, or: spawn mission release --source %s --expect-hold %s\n' \
          "$early_id" "$missions" "$(printf '%s' "$released" | head -c 300 | tr '\n' ' ')" "$missions" "$early_id" >&2
      fi
    fi
  fi
  return 0
}

# publish_mirror: the deployed main to the mirror, if one is set (header,
# "The mirror"). A plain push from the missions repo, never forced: a mirror
# whose main HEAD does not contain refuses it. Never fails, and never waits
# past $mirror_secs: the push and, after a refusal, the question what the
# mirror's main is share that bound. Whatever goes wrong is one line.
publish_mirror() {
  [ -n "${mirror-}" ] || return 0
  local shown out code=0 theirs="" left start=$SECONDS
  # A URL's user stays out of the deploy's output (one with a password was
  # refused at the start: mirror_credential).
  shown=$(printf '%s' "$mirror" | sed -E 's#^([A-Za-z0-9+.-]+://)[^/]*@#\1#') || shown="(SPAWN_DEPLOY_MIRROR)"
  # --no-follow-tags: main and nothing else, whatever push.followTags says.
  out=$(LC_ALL=C GIT_TERMINAL_PROMPT=0 timeout --kill-after=5 "$mirror_secs" \
    git --git-dir="$missions" push -q --no-follow-tags "$mirror" "$head:refs/heads/main" 2>&1 </dev/null) || code=$?
  case $code in
  0) say "published main $head to the mirror $shown" ;;
  124 | 137)
    printf 'deploy: the mirror %s did not take main %s within %s s (SPAWN_DEPLOY_MIRROR_SECS); not published, the deploy is live\n' \
      "$shown" "$head" "$mirror_secs" >&2
    ;;
  *)
    if [[ $out == *"[rejected]"* ]]; then
      # git's own refusal of a push that is no fast-forward.
      left=$((mirror_secs - (SECONDS - start)))
      [ "$left" -ge 1 ] && theirs=$(GIT_TERMINAL_PROMPT=0 timeout --kill-after=5 "$left" \
        git --git-dir="$missions" ls-remote "$mirror" refs/heads/main 2>/dev/null </dev/null | cut -f1) || theirs=""
      printf 'deploy: the mirror %s refused main %s: its main is %s, which %s does not contain; never forced, so not published (the deploy is live): bring the two together by hand\n' \
        "$shown" "$head" "${theirs:-not known (it did not answer)}" "$head" >&2
    else
      printf 'deploy: could not publish main %s to the mirror %s (git push exit %s: %s); the deploy is live\n' \
        "$head" "$shown" "$code" "$(printf '%s' "${out//"$mirror"/$shown}" | head -c 300 | tr '\n' ' ')" >&2
    fi
    ;;
  esac
  return 0
}

# Every exit from here on: the export scratch and cutover dir go first;
# after a failure with the integrator stopped, a pending deploy is completed
# and the services restart; then the owner's hold on the missions repo is
# released — and only AFTER that do the four `.staged` artifacts go, because
# a first-rollout deploy whose live binary is marker-free releases through
# `$live/bin/spawn.staged` (hold_bin resolves it); last, after a deploy that
# succeeded, its main is published to the mirror.
export_dir=${TMPDIR:-/tmp}/spawn-deploy-export-$(id -u)
stopped=0
completing_at_start=0
# Set only after controller.sh activate returns: the build->activate pin
# marker (named with this deploy's PID) is removed by activate itself on
# success; on_exit removes it when the deploy aborts in the build->activate
# window so no stale live-looking pin outlives this process (Codex R4 P1 #1).
controller_activated=0
on_exit() {
  local status=$?
  # R6-3: the trap must run every cleanup/restart/release/record step even if
  # one rm or release fails. Under `set -e` a failing `rm -rf "$export_dir"`
  # (e.g. a fault-injected or unwritable scratch) would abort the trap before
  # the stopped integrator is restarted and before the hold is released via
  # $live/bin/spawn.staged; `set +e` plus per-step `|| true` makes the trap
  # best-effort end-to-end while the original exit status is preserved.
  set +e
  rm -rf "$export_dir" || true
  [ -z "${cutover_dir-}" ] || rm -rf "$cutover_dir" || true
  # main #473: remove the build->activate pin marker named with this deploy's
  # PID when controller.sh activate did not return (abort in the
  # build->activate window). On success activate clears the markers itself and
  # sets controller_activated=1. Best-effort like every other trap step.
  if [ "$controller_activated" != 1 ] && [ -n "${controller_dir-}" ]; then
    rm -f -- "$(dirname "$controller_dir")/.pins/$(basename "$controller_dir").$$" 2>/dev/null || true
  fi
  if [ "$status" -ne 0 ] && [ "$stopped" = 1 ]; then
    printf "deploy: failed (exit %s); restarting the services\n" "$status" >&2
    [ "$completing_at_start" = 1 ] || (complete_pending) || printf "deploy: the pending deploy is not complete: %s\n" "$pending" >&2
    if [ "$edge_mode" = go-uds ]; then
      systemctl --user restart spawn-loop spawn-integrate || printf "deploy: the restart failed too: systemctl --user status spawn-integrate\n" >&2
    else
      restart || printf "deploy: the restart failed too: systemctl --user status spawn-integrate\n" >&2
    fi
  fi
  release_hold || true
  # R5-2: the staged CAS binaries/web must outlive release_hold (the trap's
  # release may exec $live/bin/spawn.staged via hold_bin); remove them only
  # now, after the hold is released or its hint printed. R6-3: a failed
  # removal must not skip record_finished or the mirror publish.
  rm -rf "$live/bin/spawn.staged" "$live/bin/spawn-hc.staged" "$live/bin/spawn-node-gateway.staged" "$live/web.staged" || true
  record_finished "$status" || true
  # "|| true": nothing in it can become the deploy's status.
  [ "$status" -ne 0 ] || publish_mirror || true
}

# record_finished <status>: how this deploy ended, one deploy.finished
# (header, "How it ended"). Never fails: a record that cannot be written is
# said. Its own environment, so it runs on any exit.
record_finished() {
  [ "${locked-}" = 1 ] || return 0
  local ok=true reason="" commit out
  commit=${head:-$(git rev-parse HEAD 2>/dev/null)} || commit=""
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || {
    printf 'deploy: no commit to record how the deploy ended\n' >&2
    return 0
  }
  if [ "$1" -ne 0 ]; then
    ok=false
    reason=${last_error:-exit $1}
    reason=$(printf '%s' "$reason" | sed -E 's#[A-Za-z][A-Za-z0-9+.-]*://[^[:space:]]*#<url>#g' | head -c 500)
  fi
  # R10-1: record the ending through run_with_spawn_env so the EXIT trap's
  # deploy.finished write uses the startup-validated DATABASE_URL even when
  # hold_landings died on a mid-build poisoned spawn.env.
  if ! out=$(run_with_spawn_env "$live/bin/spawn" mission deployed --head "$commit" --ok "$ok" \
      --by "$([ -n "${on_main-}" ] && echo landing || echo owner)" --reason "$reason" 2>&1); then
    printf 'deploy: could not record how the deploy ended (%s)\n' "$(printf '%s' "$out" | head -c 300 | tr '\n' ' ')" >&2
  fi
  return 0
}
# R10-1/R12-1/R13-1: the spawn.env latches MUST exist before the EXIT trap
# is registered: an exit between here and the startup load block below runs
# on_exit with spawn_env_loaded still 0, and run_with_spawn_env takes the
# fail-closed checked_env_python --exec path (one nonblocking validated
# open, uppercase-policy + attribute pre-flight, Rust-parity credential
# gate; zero dot-source/eval) instead of assuming a loaded environment.
# spawn_env_failed is set by the startup load block when the authoritative
# load is refused; from then on the trap's cleanup CLI calls return 1 at
# once instead of re-reading the rejected file.
spawn_env_loaded=0
spawn_env_failed=0
trap on_exit EXIT

landed="" on_main=""
[ "${1-}" = --landed ] && { landed=1; shift; }
if [ "${1-}" = --main ] && [ $# -eq 1 ]; then
  on_main=1
  shift
  set -- /dev/null
fi
[ $# -eq 1 ] || die "usage: deploy/deploy.sh <verdict-file> | --landed <outcome-file> | --main (see the header)"
verdict_file=$1
[ -n "$on_main" ] || [ -f "$verdict_file" ] || die "no ${landed:+outcome}${landed:-verdict} file $verdict_file"
# R13-1 P1-2: the verdict path is fixed by the caller's positional argument
# and must never be overwritten by a spawn.env key (the key policy already
# blocks lowercase `verdict_file`; the readonly makes a bash-level override
# fail too). field/outcome_field read it for the whole deploy.
readonly verdict_file
field() { jq -er --arg name "$1" '.[$name] // empty | strings' "$verdict_file"; }
# outcome_field <name>: a field of the outcome record of a --landed file.
outcome_field() { jq -er --arg name "$1" '.outcome[$name] // empty | strings' "$verdict_file"; }

# The disk guard: a build that fills the disk takes the live fleet's
# database and logs down with it.
mkdir -p "$target"
for dir in "${TMPDIR:-/tmp}" "$target"; do
  free=$(df -P -BG "$dir" | awk 'NR == 2 { sub("G", "", $4); print $4 }')
  [ "$free" -ge "$min_free_gb" ] ||
    die "$dir has ${free} GB free, the deploy needs $min_free_gb (SPAWN_DEPLOY_MIN_FREE_GB): free some space first"
done

# The mirror (header, "The mirror") and edge mode: the environment's value,
# an empty one too, before spawn.env's. The integrator drain follows the same
# caller-wins precedence (R8-1): capture the invocation value around sourcing
# spawn.env, remember what the FILE persisted, then restore the caller value
# so an operator's `SPAWN_INTEGRATE_DRAIN_SECS=... deploy.sh` overrides the
# persisted file for hold sizing (exactly like mirror_env/edge_mode_env). The
# persisted spelling itself is validated fail-closed by
# validate_persisted_integrate_drain_secs; an invocation-only invalid value
# never reaches that validator and keeps the warn + 7200 fallback in
# effective_units_stop_secs.
mirror_env=${SPAWN_DEPLOY_MIRROR+set} mirror=${SPAWN_DEPLOY_MIRROR-}
edge_mode_env=${SPAWN_DEPLOY_EDGE_MODE+set} edge_mode=${SPAWN_DEPLOY_EDGE_MODE:-legacy}
integrate_drain_env=${SPAWN_INTEGRATE_DRAIN_SECS+set}
integrate_drain_env_val=${SPAWN_INTEGRATE_DRAIN_SECS-}
# R14 P1-6: scrub the drain capture key, the three DB/credential names and
# EVERY inherited PG* variable (prefix expansion catches PGHOSTADDR,
# PGSERVICE, PGOPTIONS, PGPASSWORD, ... not just the R13 nine) before the
# authoritative load, so the startup shell's database source is exactly
# what spawn.env (and its credential directory) establishes. A readonly or
# otherwise un-unsettable scrub target fails the deploy closed (and latches
# spawn_env_failed so the EXIT trap takes the safe branch). The Python
# --exec/--db-exec layers scrub the same PG* surface independently.
# R14-P1-6-SCRUB-BEGIN (extracted verbatim by deploy/test-deploy.sh R14)
for _scrub_k in SPAWN_INTEGRATE_DRAIN_SECS SPAWN_DATABASE_URL DATABASE_URL CREDENTIALS_DIRECTORY "${!PG@}"; do
  if ! unset "$_scrub_k" 2>/dev/null; then
    spawn_env_failed=1
    die "could not scrub inherited variable $_scrub_k before loading $live/spawn.env"
  fi
done
unset _scrub_k
# R14-P1-6-SCRUB-END
# The earlier check_env_file invocation near the top of this file is a
# DIAGNOSTIC gate on its OWN separate open of $live/spawn.env: it runs the
# unified --check engine and dies with a precise file:line:why before any
# deploy work. The authoritative startup load here is load_checked_env_file,
# which independently opens $live/spawn.env through checked_env_python
# --dump: a single O_RDONLY|O_NONBLOCK fd, S_ISREG on that exact fd (a
# swapped FIFO cannot block), the shared validate_line grammar, the R14
# positive allowlist (^SPAWN_[A-Z0-9_]+$ except SPAWN_CONTROLLER_PIN_PID,
# plus the four PGPASSFILE/PGPORT/PGUSER/PGDATABASE keys; every other valid
# key is validated but filtered), the Rust-parity credential resolution
# (which overrides the emitted SPAWN_DATABASE_URL with the credential-file
# secret and fails the load when resolution has no non-blank URL source),
# a bash pre-flight re-checking the same allowlist and rejecting non
# --/-x declare attributes, and then the export of the exact bytes the
# validator read over the NUL stream (count + END marker, producer wait rc
# zero). The two opens are independent; the loader does not rely on the
# diagnostic gate having passed. If the load is refused, set
# spawn_env_failed so the EXIT trap's cleanup CLI calls take the immediate
# return-1 branch instead of re-running --exec on the rejected file, then
# die through the normal path.
if ! load_checked_env_file "$live/spawn.env"; then
  spawn_env_failed=1
  die "could not load validated $live/spawn.env"
fi
# R10-1/R12-1/R13-1: the startup load is complete and the validated pairs
# are exported in this shell. From here on run_with_spawn_env takes the
# latch=1 fast path and never re-reads or re-loads spawn.env, even from the
# EXIT trap after a mid-build poison die.
spawn_env_loaded=1
persisted_integrate_drain_set=${SPAWN_INTEGRATE_DRAIN_SECS+set}
persisted_integrate_drain_val=${SPAWN_INTEGRATE_DRAIN_SECS-}
[ -n "$mirror_env" ] || mirror=${SPAWN_DEPLOY_MIRROR-}
[ -n "$edge_mode_env" ] || edge_mode=${SPAWN_DEPLOY_EDGE_MODE:-legacy}
if [ -n "$integrate_drain_env" ]; then
  export SPAWN_INTEGRATE_DRAIN_SECS=$integrate_drain_env_val
fi
validate_edge_mode
if [ "$edge_mode" = go-uds ]; then
  check_phase2_cutover "${SPAWN_DEPLOY_UNITS_DIR:-$repo/deploy/systemd}" ||
    die "phase2 cutover precheck failed before backup; nothing was deployed and no service was touched"
fi
# R8-1: validate the persisted drain BEFORE any backup/build. The second call
# at the top of hold_landings re-reads the file and catches a mid-build edit.
validate_persisted_integrate_drain_secs

# mirror_credential <url>: the URL carries a credential (header, "The
# mirror"): an http(s) URL with any user part, any other <scheme>:// URL
# with a user:password. A transport prefix (<helper>::) is looked through;
# a path, and scp's git@host:path, carry none.
mirror_credential() {
  local url=$1 scheme authority
  while [[ $url =~ ^[A-Za-z0-9+.-]+::(.*)$ ]]; do url=${BASH_REMATCH[1]}; done
  [[ $url =~ ^([A-Za-z][A-Za-z0-9+.-]*)://([^/]*) ]] || return 1
  scheme=${BASH_REMATCH[1],,} authority=${BASH_REMATCH[2]}
  [[ $authority == *@* ]] || return 1
  case $scheme in http | https) return 0 ;; esac
  [[ ${authority%@*} == *:* ]]
}
# The mirror is refused when it carries one, before anything is done. The
# text first, so such a URL is never an argument, not even here; then what
# git would push to: the remote's URLs when it names a remote of the
# missions repo (as git rewrites them), else the URL under every
# url.<base>.insteadOf and pushInsteadOf whose prefix it starts with (git
# takes the longest; any one that would add a credential refuses). Nothing
# here prints a URL.
if [ -n "$mirror" ]; then
  mirror_fix="put the credential in a credential helper (gh auth setup-git) or use a deploy key over ssh, never in the URL (git passes a URL to its helpers as an argument, readable in /proc by every process on this host); SPAWN_DEPLOY_MIRROR= (empty) in the environment deploys without the mirror"
  case $mirror in -*) die "SPAWN_DEPLOY_MIRROR starts with '-': name a URL or a remote of $missions" ;; esac
  ! mirror_credential "$mirror" ||
    die "SPAWN_DEPLOY_MIRROR is a URL that carries a credential (not printed); nothing was deployed: $mirror_fix"
  mirror_urls=$(git --git-dir="$missions" remote get-url --push --all -- "$mirror" 2>/dev/null) ||
    mirror_urls=$(git --git-dir="$missions" config --get-regexp '^url\..*\.(pushinsteadof|insteadof)$' 2>/dev/null |
      while read -r mirror_key mirror_prefix; do
        mirror_key=${mirror_key#url.}
        case $mirror in "$mirror_prefix"*) printf '%s\n' "${mirror_key%.*}${mirror#"$mirror_prefix"}" ;; esac
      done) || mirror_urls=""
  while IFS= read -r mirror_url; do
    ! mirror_credential "$mirror_url" ||
      die "the mirror $mirror (SPAWN_DEPLOY_MIRROR) is pushed to a URL that carries a credential (not printed; see remote.*.url, remote.*.pushurl and url.*.insteadOf in git's configuration); nothing was deployed: $mirror_fix"
  done <<<"$mirror_urls"
fi

# gate_mode_file: the PID-stamped mode record the running integrator writes
# next to its gate-env file (spawn-cli gate::write_gate_mode): the first
# line is "<pid> units" or "<pid> children", written atomically mode 0600.
gate_mode_file() {
  printf '%s.mode' "${SPAWN_GATE_ENV_FILE:-$HOME/.config/spawn/gate-env}"
}

# units_mode_pid: the STRICT R5 read of the RUNNING integrator's gate mode.
# Prints the MainPID and returns 0 ONLY when the unit reports a positive
# numeric MainPID, the mode file is readable and its first line is exactly
# "<that pid> units", and the unit is active — in that order. The MainPID is
# queried exactly once per call (the R3-H harness counts the sequence state
# across the decision call and the stop re-verification: exactly two reads):
# the PID-stamped marker is matched against the freshly reported MainPID
# BEFORE the is-active gate, so a stale marker or a replaced process fails on
# the marker comparison without a second `show`; is-active last confirms the
# matched record belongs to the running unit. The exact comparison (the
# record carries a trailing space before "units" and the pid is the whole
# token) means pid 42 never matches a record stamped 4242 or a lookalike
# "42429 units". Returns 1 with no output for every other state: no numeric
# MainPID (legacy unit or a fake systemctl without FAKE_INTEGRATOR_PID), a
# "children" record, a stale pid, an unreadable/replaced marker, or an
# inactive unit whose marker still matches. There is deliberately NO
# binary-grep fallback: the installed binary's strings say what it can do,
# not what the integrator actually chose at startup; every mismatch fails
# CLOSED to drain (decision time) or to a refusal (stop time, recorded units
# decision).
units_mode_pid() {
  local pid content mode_file
  pid=$(systemctl --user show -p MainPID --value spawn-integrate 2>/dev/null) || pid=""
  [[ $pid =~ ^[1-9][0-9]*$ ]] || return 1
  mode_file=$(gate_mode_file)
  [ -r "$mode_file" ] || return 1
  IFS= read -r content <"$mode_file" 2>/dev/null || return 1
  [ "$content" = "$pid units" ] || return 1
  systemctl --user is-active --quiet spawn-integrate 2>/dev/null || return 1
  printf '%s' "$pid"
}

# integrator_uses_units: boolean wrapper for the hold_landings need
# calculation. The stop decision itself is captured once (see
# deploy_stop_mode/deploy_stop_units_pid) and re-verified in stop_integrator.
integrator_uses_units() {
  local pid
  pid=$(units_mode_pid 2>/dev/null) || return 1
  [ -n "$pid" ]
}

# drain_supported: the installed binary has `spawn integrate --drain` (its
# usage line names it). Read from the file: a binary without it must never
# be run with --drain or sent SIGUSR1, whose default action ends a process.
drain_supported() {
  LC_ALL=C grep -aqE 'usage: spawn integrate [][a-z<> |-]*--drain' "$live/bin/spawn" 2>/dev/null
}

# effective_units_stop_secs (R6-2): size the landing-hold window for the strict
# `units` stop decision from EVERY bound that can stretch the stop or the
# post-stop tail, instead of the old hardcoded `drain_secs + 600` with a
# silent clamp to 86400. The effective window is the max of:
#   1. drain_secs — this deploy's own drain wait (SPAWN_DEPLOY_DRAIN_SECS,
#      default 3600, already validated 1..85800 by the early bound check);
#   2. own_window — the running integrator's own SIGTERM/drain bound
#      (SPAWN_INTEGRATE_DRAIN_SECS from the deploy invocation environment when
#      set — that value wins over the file via the capture/restore around
#      sourcing spawn.env — else the value in $live/spawn.env that the unit's
#      EnvironmentFile reads; the persisted spelling is separately validated
#      1..=86400 by validate_persisted_integrate_drain_secs before the build
#      and again at hold_landings). Only leading/trailing whitespace is trimmed
#      (trim_ends; an interior CR survives and is rejected) and the value must
#      be base-10 whole digits with leading zeros stripped by parameter
#      expansion, so '070000' is the decimal 70000 and '08600' is 8600 rather
#      than a Bash octal error; an invocation-only all-zero/empty/non-numeric
#      value (the persisted file unset/valid) -> the integrator default 7200
#      with a warning matching integrate.rs's >=1 rule; more than 9 digits
#      dies cleanly before any 64-bit arithmetic) plus the 60 s systemd
#      stop margin the shipped unit leaves (TimeoutStopSec=7260 = 7200 + 60);
#   3. unit_timeout — the running unit's actual TimeoutStopUSec, read with
#      `systemctl --user show -p TimeoutStopUSec --value spawn-integrate`.
#      A nonzero show exit is a real read failure: the function captures the
#      rc and dies BEFORE touching the integrator; the 7260 default is
#      reserved for show_rc==0 with empty trimmed stdout. Non-empty spans go
#      through the strict full-string systemd.time(7) parser (embedded Python
#      with exact fractions.Fraction seconds factors and ceiling via
#      numerator/denominator divmod — no float or precision cap, so a
#      sub-nanosecond remainder still ceilings up): ns/nsec, us/usec and the
#      micro signs, ms/msec, s/sec/second(s), m/min/minute(s), h/hr/hour(s),
#      d/day(s), w/week(s), M/month(s), y/year(s), or a bare decimal whole
#      string = seconds. The ENTIRE trimmed string must be consumed: unknown
#      units, trailing junk, a unitless token in a multi-token span and
#      total_s <= 0 (0 / 0s, which systemd treats as infinity) all fail
#      closed; a ceiling with more than 9 digits dies before Bash arithmetic.
# `infinity` and an unparseable/unreadable span die fail-closed (an unbounded
# or unreadable stop cannot be covered by the Rust hold's 86400 s cap). The
# resolved inputs are published in units_size_* globals (and the effective
# window in units_effective_stop_secs) so the caller's over-cap refusal can
# name them all. The caller MUST invoke this function directly, never inside
# $(...): a command substitution runs the body in a subshell and the basis
# globals would be lost to the caller, aborting under `set -u` (the R6 fast
# harness caught exactly this at the need_basis expansion).
# Note the truth in crates/spawn-cli/src/integrate.rs term_drains: in
# `units` mode (gates in spawn-gate-* units, a user manager answers) SIGTERM
# is NOT registered as a drain request, so the integrator exits at once and
# its gate units survive; this sizing is the conservative worst-case bound
# for the synchronous plain stop plus the migration/install/restart tail the
# hold must outlive, and the caller refuses (never clips) when eff+600 > 86400.
effective_units_stop_secs() {
  local own_raw own_trimmed own_drain own_window raw parsed show_rc=0
  units_size_own_drain=7200
  units_size_own_window=7260
  units_size_timeout_raw=""
  units_size_timeout_secs=7260
  if [ "${SPAWN_INTEGRATE_DRAIN_SECS+set}" = set ]; then
    own_raw=$SPAWN_INTEGRATE_DRAIN_SECS
  else
    read_env_var_from_file "$live/spawn.env" SPAWN_INTEGRATE_DRAIN_SECS own_raw ||
      die "could not read SPAWN_INTEGRATE_DRAIN_SECS from $live/spawn.env"
  fi
  # R7-3: strict base-10 parsing. Trim whitespace/CR first, then strip leading
  # zeros with the parameter-expansion idiom so a zero-padded value
  # ('070000', '08600') is the decimal 70000/8600 and never a Bash octal
  # (Bash arithmetic rejects '08600' as an invalid octal). An all-zero
  # string ('0', '0000') is zero/invalid -> the integrator's >=1 default 7200
  # (integrate.rs rejects drain < 1). More than 9 digits dies before any
  # arithmetic: it is far above the 86400s hold cap and would overflow Bash's
  # 64-bit integers.
  # R8-2: end-only trimming via trim_ends (parameter expansion, no `tr -d`).
  # Leading/trailing whitespace goes; an interior CR/control byte survives and
  # fails the strict ^[0-9]+$ check below instead of being silently deleted.
  trim_ends "${own_raw-}" own_raw
  if [[ $own_raw =~ ^[0-9]+$ ]]; then
    own_trimmed=${own_raw#"${own_raw%%[!0]*}"}
    if [ -z "$own_trimmed" ]; then
      say "SPAWN_INTEGRATE_DRAIN_SECS is zero ('$own_raw'); sizing the units hold with the integrator default 7200s" >&2
      own_drain=7200
    elif [ "${#own_trimmed}" -gt 9 ]; then
      die "SPAWN_INTEGRATE_DRAIN_SECS='$own_raw' is more than 9 decimal digits: it exceeds the 86400s landing-hold cap and the deploy's shell integer safety bound; set a whole number from 1 to 86400 and deploy again; the integrator was not touched"
    else
      own_drain=$own_trimmed
    fi
  else
    say "SPAWN_INTEGRATE_DRAIN_SECS is unset or not a base-10 whole number ('${own_raw:-<empty>}'); sizing the units hold with the integrator default 7200s" >&2
    own_drain=7200
  fi
  units_size_own_drain=$own_drain
  own_window=$((own_drain + 60))
  units_size_own_window=$own_window
  # R7-2: a nonzero `systemctl show` exit is a real failure to read the unit's
  # bound. Capture the rc explicitly and die BEFORE touching the integrator;
  # never collapse a nonzero exit into empty stdout and silently use 7260.
  # The 7260 default is reserved for show_rc == 0 with empty trimmed stdout.
  raw=""
  show_rc=0
  raw=$(systemctl --user show -p TimeoutStopUSec --value spawn-integrate 2>/dev/null) || show_rc=$?
  if [ "$show_rc" -ne 0 ]; then
    die "could not read spawn-integrate's TimeoutStopUSec from systemctl --user show (exit $show_rc); refusing to size the units hold with the guessed 7260s default; check the user systemd manager and deploy again; the integrator was not touched"
  fi
  # R8-2: end-only trim; an interior CR survives into the strict parser and
  # makes the span fail closed (e.g. '2<CR>h' is not rewritten to '2h').
  trim_ends "$raw" raw
  units_size_timeout_raw=$raw
  if [ -z "$raw" ]; then
    units_size_timeout_secs=7260
  elif [ "$raw" = "infinity" ]; then
    die "spawn-integrate's systemd TimeoutStopUSec is 'infinity': a units-mode stop has no bounded window, so the landing hold cannot be sized under the 86400s hold cap; set a finite TimeoutStopSec (the shipped unit uses 7260) and deploy again; the integrator was not touched"
  else
    # R8-3: STRICT full-string systemd.time(7) parser backed by exact
    # fractions.Fraction arithmetic in SECONDS (R7 used Decimal with a
    # 60-digit context, which rounded away sub-1e-60 remainders: e.g.
    # '85800s 0.<63 zeros>1ns' must ceiling to 85801, not 85800). Every unit
    # maps to an exact Fraction of a second; a decimal number is parsed by
    # Fraction's exact decimal-string constructor and spans sum exactly. The
    # parser must consume the ENTIRE trimmed string with zero unmatched
    # tokens/characters: each token is a decimal number (fraction allowed)
    # followed by one official unit (the maximal alphabetic run); a bare
    # decimal alone is seconds (systemd.time's default unit). Unknown units,
    # trailing junk, a unitless token inside a multi-token span and total_s
    # <= 0 all exit nonzero and the deploy dies fail-closed. Ceiling to whole
    # seconds uses Fraction numerator/denominator divmod (exact, no float or
    # precision cap). The embedded Python is ASCII-only; the micro-sign units
    # use \u escapes.
    parsed=$(python3 -I - "$raw" <<'PY' 2>/dev/null
import re
import sys
from fractions import Fraction

# Exact seconds factor for every systemd.time(7) unit spelling.
UNIT_S = {
    "ns": Fraction(1, 1000000000), "nsec": Fraction(1, 1000000000),
    "us": Fraction(1, 1000000), "usec": Fraction(1, 1000000),
    "\u00b5s": Fraction(1, 1000000), "\u03bcs": Fraction(1, 1000000),  # U+00B5 micro sign / U+03BC Greek mu; ASCII source escapes
    "ms": Fraction(1, 1000), "msec": Fraction(1, 1000),
    "s": Fraction(1), "sec": Fraction(1), "second": Fraction(1), "seconds": Fraction(1),
    "m": Fraction(60), "min": Fraction(60), "minute": Fraction(60), "minutes": Fraction(60),
    "h": Fraction(3600), "hr": Fraction(3600), "hour": Fraction(3600), "hours": Fraction(3600),
    "d": Fraction(86400), "day": Fraction(86400), "days": Fraction(86400),
    "w": Fraction(604800), "week": Fraction(604800), "weeks": Fraction(604800),
    "M": Fraction(2629800), "month": Fraction(2629800), "months": Fraction(2629800),
    "y": Fraction(31557600), "year": Fraction(31557600), "years": Fraction(31557600),
}

raw = sys.argv[1].strip()
if not raw:
    sys.exit(2)

num_re = re.compile(r"[0-9]+(?:\.[0-9]+)?")
unit_re = re.compile(r"[A-Za-z" + "\u00b5\u03bc" + r"]+")  # micro signs via escapes; source stays ASCII

def parse_span(text):
    total_s = Fraction(0)
    pos = 0
    n = len(text)
    tokens = 0
    while pos < n:
        while pos < n and text[pos] in " \t":
            pos += 1
        if pos >= n:
            break
        mnum = num_re.match(text, pos)
        if not mnum:
            return None  # junk or a unitless token where a number must start
        pos = mnum.end()
        while pos < n and text[pos] in " \t":
            pos += 1
        munit = unit_re.match(text, pos)
        if not munit:
            return None  # a number without a unit (legal only as the whole string)
        unit = munit.group(0)
        pos = munit.end()
        factor = UNIT_S.get(unit)
        if factor is None:
            return None  # unknown/unsupported unit
        total_s += Fraction(mnum.group(0)) * factor
        tokens += 1
    return total_s if tokens > 0 else None

# A bare decimal number as the WHOLE string is seconds (systemd.time default).
if re.fullmatch(r"[0-9]+(?:\.[0-9]+)?", raw):
    total_s = Fraction(raw)
else:
    total_s = parse_span(raw)
    if total_s is None:
        sys.exit(2)

if total_s <= 0:
    sys.exit(3)  # 0 / 0s: systemd treats TimeoutStopSec=0 as infinity

q, r = divmod(total_s.numerator, total_s.denominator)
secs = q + (1 if r > 0 else 0)
print(secs)
PY
) || parsed=""
    if ! [[ $parsed =~ ^[0-9]+$ ]] || [ "$parsed" -lt 1 ]; then
      die "could not parse spawn-integrate's TimeoutStopUSec '$raw' as a strict systemd.time(7) span (full-string units ns/nsec, us/usec/µs/μs, ms/msec, s/sec/second(s), m/min/minute(s), h/hr/hour(s), d/day(s), w/week(s), M/month(s), y/year(s), plus a bare decimal = seconds; e.g. '2h 1min 30s'; 'infinity' is handled separately); fix the unit's TimeoutStopSec and deploy again; the integrator was not touched"
    fi
    # R7-1 bash overflow guard: a ceiling with more than 9 digits cannot be
    # safely compared/added by Bash's 64-bit arithmetic and is already far over
    # the 86400s hold cap; die cleanly before any arithmetic or unit touch.
    if [ "${#parsed}" -gt 9 ]; then
      die "spawn-integrate's TimeoutStopUSec '$raw' parses to ${parsed} ceiling seconds, beyond the 86400s landing-hold cap and the deploy's 9-digit shell integer safety bound; set a finite TimeoutStopSec whose window fits the cap and deploy again; the integrator was not touched"
    fi
    units_size_timeout_secs=$parsed
  fi
  local eff=$drain_secs
  [ "$own_window" -gt "$eff" ] && eff=$own_window
  [ "$units_size_timeout_secs" -gt "$eff" ] && eff=$units_size_timeout_secs
  # Publish in the caller's shell: hold_landings declares
  # units_effective_stop_secs local and reads it after this direct call; the
  # units_size_* basis variables are plain globals assigned above.
  units_effective_stop_secs=$eff
}

# hold_landings [now]: no task lands on the missions repo while the integrator
# drains or stops, nor until this deploy ends (header, "Draining"). The stop
# mode is decided ONCE here (R3 P1-5) and published in deploy_stop_mode
# (now|units|drain) plus deploy_stop_units_pid; stop_integrator consumes the
# decision and re-verifies the units record before acting. The hold decision
# preserves ownership and pre-existing holds:
#   Case 1  no active hold: take the deploy's own with a TTL covering the wait
#     (SPAWN_SOURCE_HOLD_SECS=$hold_ttl after sourcing spawn.env), atomically
#     with --if-unheld on a CAS-capable binary so a hold won in the list→hold
#     race is not stolen (a 40001 conflict fails the deploy closed).
#   Case 1b the active hold is the one THIS deploy already owns: the pending
#     completion calls hold_landings with `now` first and the main path calls
#     it again in the same process (P1-3). Keep ownership; when the remaining
#     bound is shorter than the new need, renew atomically with
#     --expect-hold <our id> and record the renewed id; an operator who
#     replaced our hold makes existing_id differ and falls through to Case 3.
#   Case 2  an active "owner gate " hold (deploy/hold.sh) we do not own: this
#     deploy takes its release contract; renew with --expect-hold <id> when
#     its remaining bound is shorter than the need.
#   Case 3  any other reason (a manual operator hold, or our id replaced by an
#     operator): never own or release it; clear our ownership ids so the exit
#     trap cannot name the new hold; if its remaining bound cannot cover the
#     wait, die BEFORE stopping the integrator with a stable refusal phrase;
#     otherwise leave it and log that it survives the deploy.
# `now` marks the pending-completion path, which stops without a drain and
# needs only the 600 s margin. The `drain` decision needs drain_secs + 600
# (the early 1..85800 bound makes that at most the 86400 s hold cap). The
# strict `units` decision (R6-2) sizes the need from effective_units_stop_secs:
# max(drain_secs, SPAWN_INTEGRATE_DRAIN_SECS+60, the unit's actual
# TimeoutStopUSec ceiling) + 600, and DIES naming every input when that exceeds
# 86400 instead of the old hardcoded drain_secs+600 with a silent clamp. The
# semantics are documented truthfully in R6-4: with gates in units of their
# own the integrator's SIGTERM is its default immediate exit (term_drains is
# false because it requires !units), while the spawn-gate-* units survive and
# are adopted; the sizing is the conservative bound for the synchronous plain
# stop and the migration/install/restart tail the hold must outlive. Run
# before `stopped=1`: a refusal or a hold that cannot be taken stops the
# deploy with the integrator untouched.
hold_landings() {
  hold_landings_ran=1
  local now_arg="${1-}" now_ms need_secs configured_hold_secs hold_ttl need_basis units_effective_stop_secs
  local fresh_drain="" fresh_drain_found=0
  # R4-3: every hold mutation needs a CAS-capable binary (live or the fresh
  # staged build). Resolve once; the exact refusal phrase is the contract.
  hold_cas_or_die
  # R9-1 (Codex CR R8 P1): re-check the spawn.env SYNTAX at the pre-hold
  # gate too. The backup/build/stage window can rewrite $live/spawn.env into
  # a form the shell source at startup tolerated differently from
  # systemd's EnvironmentFile parser — a CRLF line, an `export ` prefix, an
  # unclosed quote, a metacharacter, or a `#` comment whose trailing
  # backslash continues the line onto the next assignment (so a poisoned
  # SPAWN_INTEGRATE_DRAIN_SECS=0 hides behind it). check_env_file is the
  # same classifier the startup gate uses; dying here happens BEFORE the
  # persisted validator, the stop-mode decision, any MainPID read, any hold
  # mutation or integrator touch, and the EXIT trap only restarts a stopped
  # integrator (stopped is still 0 here).
  check_env_file "$live/spawn.env"
  # R8-1: re-validate the persisted drain NOW. The backup/build/stage window
  # may have rewritten $live/spawn.env; this runs before the stop-mode
  # decision, any MainPID read, hold mutation or systemctl stop, so a poisoned
  # file (e.g. a mid-build rewrite to 0000) dies with the integrator untouched.
  validate_persisted_integrate_drain_secs
  # R9-2 (Codex CR R8 P2-2): a mid-build edit that stays syntactically valid
  # and passes the validator (e.g. 7200 -> 86000) must still size THIS hold
  # from the fresh file value when the caller did not pass an invocation
  # override. The startup capture restored the caller env over the sourced
  # file value, so without this refresh the hold window would use the stale
  # startup value and under-size the units/drain window. An explicit caller
  # override (integrate_drain_env=set) keeps precedence and skips the
  # refresh; a key removed mid-build unsets the variable so downstream
  # defaults apply exactly as at a fresh start.
  if [ -z "${integrate_drain_env-}" ]; then
    read_env_var_from_file "$live/spawn.env" SPAWN_INTEGRATE_DRAIN_SECS fresh_drain fresh_drain_found ||
      die "could not read SPAWN_INTEGRATE_DRAIN_SECS from $live/spawn.env"
    if [ "$fresh_drain_found" -eq 1 ]; then
      export SPAWN_INTEGRATE_DRAIN_SECS="$fresh_drain"
    else
      unset SPAWN_INTEGRATE_DRAIN_SECS
    fi
  fi
  now_ms=$(date +%s%3N)
  # --- the single stop-mode decision (P1-5) ---
  deploy_stop_units_pid=""
  if [ "$now_arg" = now ]; then
    deploy_stop_mode=now
    need_secs=600
    need_basis="the pending-completion stop is immediate (SIGKILL-first) and needs only the fixed 600s margin"
  elif deploy_stop_units_pid=$(units_mode_pid 2>/dev/null); then
    deploy_stop_mode=units
    # R6-2: every configured stop bound feeds the window; the helper dies
    # fail-closed on infinity/unparseable TimeoutStopUSec. Direct call (see
    # the helper's contract comment) so its units_size_* basis globals and
    # units_effective_stop_secs survive in this shell.
    effective_units_stop_secs
    need_secs=$((units_effective_stop_secs + 600))
    need_basis="units stop window ${units_effective_stop_secs}s = max(SPAWN_DEPLOY_DRAIN_SECS=$drain_secs, SPAWN_INTEGRATE_DRAIN_SECS=$units_size_own_drain plus the 60s unit margin = $units_size_own_window, TimeoutStopUSec '${units_size_timeout_raw:-<empty>}' parsed as ${units_size_timeout_secs}s); plus the 600s post-stop margin"
    if [ "$need_secs" -gt 86400 ]; then
      die "the units-mode landing hold needs ${need_secs}s, above the spawn hold cap of 86400s (${need_basis}); lower SPAWN_DEPLOY_DRAIN_SECS and/or SPAWN_INTEGRATE_DRAIN_SECS and set the unit's TimeoutStopSec to a finite value whose window fits the cap, then deploy again; the integrator was not touched"
    fi
  else
    deploy_stop_mode=drain
    need_secs=$((drain_secs + 600))
    # The early bound (SPAWN_DEPLOY_DRAIN_SECS 1..85800) guarantees
    # need_secs <= 86400; the clamp is a defense-in-depth no-op.
    [ "$need_secs" -le 86400 ] || need_secs=86400
    need_basis="SPAWN_DEPLOY_DRAIN_SECS=$drain_secs drain wait plus 600s margin (the drain bound is capped at 85800)"
  fi
  configured_hold_secs=${SPAWN_SOURCE_HOLD_SECS-}
  if [ -z "$configured_hold_secs" ]; then
    # R10-1: read the persisted TTL with the pure byte reader (never a source,
    # never shell evaluation), exactly like the R9-2 drain refresh; the value
    # still goes through the strict numeric/clamp validation below. R14 P1-3:
    # a missing/unreadable/corrupt file here is a hard failure, not a silent
    # 10800 fallback.
    read_env_var_from_file "$live/spawn.env" SPAWN_SOURCE_HOLD_SECS configured_hold_secs ||
      die "could not read SPAWN_SOURCE_HOLD_SECS from $live/spawn.env"
  fi
  [[ $configured_hold_secs =~ ^[1-9][0-9]*$ ]] || configured_hold_secs=10800
  [ "$configured_hold_secs" -le 86400 ] || configured_hold_secs=86400
  hold_ttl=$configured_hold_secs
  [ "$hold_ttl" -ge "$need_secs" ] || hold_ttl=$need_secs
  [ "$hold_ttl" -le 86400 ] || hold_ttl=86400

  # --- fail-closed hold list (P1-2): a list failure or a non-array shape
  # means the ownership state is unknown; never guess a Case 1 acquire. ---
  local holds list_rc=0
  holds=$(mission_holds_json) || list_rc=$?
  if [ "$list_rc" -ne 0 ] || ! printf '%s' "$holds" | jq -e '.holds | type == "array"' >/dev/null 2>&1; then
    die "could not list active holds on $missions before stopping the integrator (spawn mission list failed or returned an unexpected shape); the integrator was not touched"
  fi
  local existing_id existing_reason existing_expires_ms rem_secs
  existing_id=$(printf '%s' "$holds" | jq -r --arg s "$missions" '[.holds[]? | select(.source == $s)] | first | .hold // empty' 2>/dev/null) || existing_id=""
  if [ -z "$existing_id" ]; then
    # Case 1 — no active hold: the deploy's own, TTL sized to the wait,
    # always atomic with --if-unheld so a hold won in the list→hold race is
    # not stolen (a 40001 conflict fails the deploy closed).
    local held
    # R10-1: the per-call TTL override is passed via `env` on top of the
    # startup-validated environment; no re-source of the mutable file.
    held=$(run_with_spawn_env env SPAWN_SOURCE_HOLD_SECS="$hold_ttl" \
      "$HOLD_BIN" mission hold --source "$missions" --reason "deploy: no landing while the integrator drains and stops" --if-unheld 2>&1) ||
      die "could not hold landings on $missions before stopping the integrator (above); the integrator was not touched"
    deploy_hold_id=$(printf '%s' "$held" | jq -r '.hold // empty' 2>/dev/null) || deploy_hold_id=""
    [ -n "$deploy_hold_id" ] ||
      die "the hold on $missions was accepted but returned no hold id: $(printf '%s' "$held" | head -c 300 | tr '\n' ' ')"
    say "held landings on $missions until the deploy ends (hold ${deploy_hold_id}, TTL ${hold_ttl}s covers the ${need_secs}s need; stop mode ${deploy_stop_mode})"
    # R6-4: log the exact sizing derivation on the success path as well. The
    # same need_basis names every input on the cap/refusal die paths; printing
    # it here makes the 7860/690/661 rows and the TimeoutStopUSec parse (incl.
    # the 500ms ceiling) auditable in a successful deploy log. Separate line
    # so the pinned one-line announcement above stays byte-stable.
    say "hold sizing basis: ${need_basis}"
    return 0
  fi

  existing_reason=$(printf '%s' "$holds" | jq -r --arg s "$missions" '[.holds[]? | select(.source == $s)] | first | .reason // ""' 2>/dev/null) || existing_reason=""
  existing_expires_ms=$(printf '%s' "$holds" | jq -r --arg s "$missions" '[.holds[]? | select(.source == $s)] | first | .expires_ms // 0' 2>/dev/null) || existing_expires_ms=0
  [[ $existing_expires_ms =~ ^[0-9]+$ ]] || existing_expires_ms=0
  rem_secs=$(( (existing_expires_ms - now_ms) / 1000 ))
  [ "$rem_secs" -ge 0 ] || rem_secs=0

  # Case 1b — P1-3: the active hold is ours from an earlier hold_landings
  # call in this same process (the pending path's `now` call). Renew the
  # exact id atomically when the main path's longer need outlives it.
  if [ -n "${deploy_hold_id-}" ] && [ "$existing_id" = "$deploy_hold_id" ]; then
    if [ "$rem_secs" -lt "$need_secs" ]; then
      local renewed_self
      renewed_self=$(run_with_spawn_env env SPAWN_SOURCE_HOLD_SECS="$hold_ttl" \
        "$HOLD_BIN" mission hold --source "$missions" --reason "$existing_reason" --expect-hold "$deploy_hold_id" 2>&1) ||
        die "could not renew our own hold $existing_id on $missions atomically before stopping the integrator (above); the integrator was not touched"
      deploy_hold_id=$(printf '%s' "$renewed_self" | jq -r '.hold // empty' 2>/dev/null) || deploy_hold_id=""
      [ -n "$deploy_hold_id" ] ||
        die "the renewed hold on $missions returned no hold id: $(printf '%s' "$renewed_self" | head -c 300 | tr '\n' ' ')"
      say "renewed our own hold $existing_id on $missions for ${hold_ttl}s as hold $deploy_hold_id (${rem_secs}s remained; the deploy needs ${need_secs}s)"
    else
      say "keeping our own hold $existing_id on $missions (${rem_secs}s remain; the deploy needs ${need_secs}s); released with its exact id when this deploy exits"
    fi
    return 0
  fi

  if [[ $existing_reason == "owner gate "* ]]; then
    # Case 2 — deploy/hold.sh's owner-gate hold, not acquired by this
    # process: take its release contract. Record the exact id IMMEDIATELY,
    # before the renewal attempt (R4-4): if the renewal fails because another
    # actor replaced the hold (40001 CAS conflict), the exit trap still
    # releases --expect-hold $existing_id, gets skipped_active_hold=<newer>,
    # and leaves the replacement intact. Only a successful renewal moves the
    # recorded id to the new hold. Renew with the exact id via CAS when its
    # remaining bound is shorter than the deploy's need.
    release_owner_gate_hold=1
    deploy_hold_id="$existing_id"
    if [ "$rem_secs" -lt "$need_secs" ]; then
      local renewed
      renewed=$(run_with_spawn_env env SPAWN_SOURCE_HOLD_SECS="$hold_ttl" \
        "$HOLD_BIN" mission hold --source "$missions" --reason "$existing_reason" --expect-hold "$existing_id" 2>&1) ||
        die "could not renew the owner-gate hold $existing_id on $missions atomically before stopping the integrator (above); the integrator was not touched"
      deploy_hold_id=$(printf '%s' "$renewed" | jq -r '.hold // empty' 2>/dev/null) || deploy_hold_id=""
      [ -n "$deploy_hold_id" ] ||
        die "the renewed owner-gate hold on $missions returned no hold id: $(printf '%s' "$renewed" | head -c 300 | tr '\n' ' ')"
      say "renewed the owner-gate hold $existing_id on $missions for ${hold_ttl}s as hold $deploy_hold_id (${rem_secs}s remained; the deploy needs ${need_secs}s)"
    else
      say "keeping the owner-gate hold $existing_id on $missions (${rem_secs}s remain; the deploy needs ${need_secs}s); released with its exact id when this deploy exits"
    fi
    return 0
  fi

  # Case 3 — a pre-existing manual operator hold, or our own hold id was
  # replaced by an operator between the two hold_landings calls (P1-3):
  # never own or release it. Drop our ownership ids so the exit trap's CAS
  # release cannot name the hold that replaced ours.
  deploy_hold_id=""
  release_owner_gate_hold=0
  if [ "$rem_secs" -lt "$need_secs" ]; then
    die "refusing to stop the integrator for a deploy on $missions: the active hold $existing_id is a manual operator hold (reason: ${existing_reason:-<none>}) with only ${rem_secs}s remaining but the deploy needs ${need_secs}s (${need_basis}); renew it with SPAWN_SOURCE_HOLD_SECS at least $hold_ttl or shorten the drain/stop bounds named above, then deploy again; the integrator and the manual hold are untouched"
  fi
  say "leaving the pre-existing manual hold $existing_id on $missions (reason: ${existing_reason:-<none>}; ${rem_secs}s remain, the deploy needs ${need_secs}s): this deploy does not own or release it"
}

# stop_unit_now: stop spawn-integrate without a drain, whatever its binary
# and its gate mode: SIGKILL to its main process first (a SIGTERM may be a
# drain request, SPAWN_INTEGRATE_TERM=drain, which would hold the stop for
# up to the unit's TimeoutStopSec), then the stop, which ends what is left
# in its cgroup. Gates in units of their own are outside it and keep
# running.
stop_unit_now() {
  systemctl --user kill --kill-whom=main --signal=SIGKILL spawn-integrate 2>/dev/null || true
  systemctl --user stop spawn-integrate
}

# stop_integrator [now]: stop the integrator according to the ONE mode
# decision hold_landings recorded (deploy_stop_mode), re-verifying the units
# record immediately before acting (R3 P1-5). A mode change or a PID/marker
# mismatch after the decision is a refusal: stopped is reset to 0 so on_exit
# does not restart anything, and die runs BEFORE any systemctl stop/kill and
# before any drain — the running integrator and its gates are untouched.
#   now  (or $1=now, the pending-completion path): plain stop at once.
#   units: the strict "<MainPID> units" record still matches the recorded
#     pid; stop the unit at once; its gate units keep running and the next
#     integrator adopts them.
#   drain: a bounded `spawn integrate --drain` (SPAWN_DEPLOY_DRAIN_SECS)
#     when the installed binary supports it, then stop_unit_now; a binary
#     without --drain gets the plain stop with the cost said.
# Landings are held first (hold_landings). Its status is the stop's.
stop_integrator() {
  local code=0 own="" own_trimmed="" short="" current_pid
  # R9-3 (Codex CR R8 P2-1): the short-bound diagnostic must compare against
  # the bound the RUNNING integrator actually started with — the persisted
  # startup capture globals — not this deploy process's invocation
  # environment. A caller override on the deploy command line (e.g.
  # SPAWN_INTEGRATE_DRAIN_SECS=86000 while $live/spawn.env persists 1) must
  # not make the warning disappear and must not produce the false
  # "drained: every gate that was running recorded its verdict" claim: the
  # running integrator read the persisted 1s bound and cuts gates at 1s.
  if [ "${persisted_integrate_drain_set-}" = set ]; then
    trim_ends "${persisted_integrate_drain_val-}" own_trimmed
    if [[ "$own_trimmed" =~ ^[0-9]+$ ]]; then
      # Octal-safe leading-zero normalization (persisted 070000 -> 70000);
      # an all-zero value normalizes to 0 so the arithmetic comparisons stay
      # well-defined (the pre-hold validator already rejects 0 upstream).
      own=${own_trimmed#"${own_trimmed%%[!0]*}"}
      [ -n "$own" ] || own=0
    else
      own=$own_trimmed
    fi
  elif [ -n "${integrate_drain_env-}" ]; then
    # R10-2 (Codex CR R9 P2-1): no persisted key in spawn.env at startup, but
    # the CALLER invoked deploy with SPAWN_INTEGRATE_DRAIN_SECS. That
    # invocation value was captured into integrate_drain_env_val before the
    # startup source/restore block and is the operator-stated bound the
    # caller-60 warning regression compares against. Read the CAPTURE, never
    # the live shell variable: R9-2's mid-build refresh exports a fresh value
    # (e.g. 86000) into this shell inside hold_landings, and that refresh must
    # not leak into this diagnostic's claim about the running integrator.
    own=${integrate_drain_env_val:-7200}
  else
    # R10-2: neither the persisted file nor a caller override named a bound at
    # startup. The already-running integrator started with integrate.rs's
    # compiled default 7200; a mid-build spawn.env refresh (or a poisoned
    # rewrite that died at the gate) cannot change what that process started
    # with, so the warning must use 7200 rather than the refreshed shell var.
    own=7200
  fi
  # The drain comparison below keeps the original regex/arithmetic on $own;
  # a non-numeric persisted value (rejected by the pre-hold validator in
  # every live path) lands in the "not a bound the running integrator started
  # with" warning arm.
  # R5-4c: a recorded `units` decision is re-verified HERE, before any stop
  # action. The strict read (one MainPID query + exact marker + is-active,
  # inside units_mode_pid) must still return the recorded pid; if the unit
  # has since gone inactive or its MainPID/marker drifted, refuse with
  # stopped=0 and die BEFORE any systemctl stop/kill: the recorded unit may
  # no longer be the one inspected, and a SIGKILL-to-main must not fire at a
  # different (or replacement) process.
  if [ "$deploy_stop_mode" = units ] && [ "${1-}" != now ]; then
    current_pid=$(units_mode_pid 2>/dev/null) || current_pid=""
    if [ -z "$current_pid" ] || [ "$current_pid" != "$deploy_stop_units_pid" ]; then
      stopped=0
      die "the integrator's gate mode changed between the hold decision and the stop (recorded MainPID ${deploy_stop_units_pid:-<none>} units; now ${current_pid:-<no strict units record: the unit may be inactive or its MainPID/marker drifted>}); refusing to stop or drain: check 'systemctl --user status spawn-integrate' and ${SPAWN_GATE_ENV_FILE:-$HOME/.config/spawn/gate-env}.mode, then deploy again; the integrator was not touched"
    fi
    say "stopping spawn-integrate: its gates run in systemd units of their own and keep running; the integrator that starts next adopts them and records each once (strict marker match, MainPID $current_pid)"
    # R6-4 truth (crates/spawn-cli/src/integrate.rs: term_drains =
    # on_term==Drain && !units && mode==Loop): in units mode the integrator
    # registers NO SIGTERM drain handler, so the SIGTERM from a plain
    # `systemctl --user stop` ends it at once. The plain stop is still the
    # correct and only stop action here: KillMode=mixed, and systemd waits up
    # to the unit's TimeoutStopSec (read live by effective_units_stop_secs).
    # The landing hold is sized for the conservative bound
    # effective_units_stop_secs + 600 (max of the integrator drain window,
    # own_drain+60 and the parsed TimeoutStopUSec ceiling, plus 600).
    # NEVER stop_unit_now here: its `kill --kill-whom=main --signal=SIGKILL`
    # is reserved for the now/drain paths and must never cut a units stop.
    # The spawn-gate-* units are units of their own (outside the integrator's
    # drain ownership) and survive the stop; the next integrator adopts them.
    systemctl --user stop spawn-integrate
    return 0
  fi
  # An already-inactive unit needs no mode decision and no drain; the stop
  # calls below are idempotent cleanup.
  if ! systemctl --user is-active --quiet spawn-integrate; then
    stop_unit_now
    return 0
  fi
  if [ "${1-}" = now ] || [ "$deploy_stop_mode" = now ]; then
    say "stopping the integrator without a drain (main must not move past the pending deploy during one); its running gates are lost"
    stop_unit_now
    return 0
  fi
  # deploy_stop_mode=drain is the normal main-path decision. An unset mode
  # means a caller skipped hold_landings; decide strictly here rather than
  # falling back to the deleted binary-grep heuristic.
  if [ -z "$deploy_stop_mode" ]; then
    if current_pid=$(units_mode_pid 2>/dev/null); then
      deploy_stop_mode=units
      deploy_stop_units_pid="$current_pid"
      stop_integrator
      return $?
    fi
    deploy_stop_mode=drain
  fi
  if drain_supported; then
    # The integrator's own bound, as its unit read it from spawn.env.
    if ! [[ $own =~ ^[1-9][0-9]{0,4}$ ]]; then
      short="the integrator's own bound (SPAWN_INTEGRATE_DRAIN_SECS) is '$own', not a bound the running integrator started with"
    elif [ "$own" -lt "$drain_secs" ]; then
      short="the integrator's own bound (SPAWN_INTEGRATE_DRAIN_SECS, $own s) is below the deploy's ($drain_secs s)"
    fi
    [ -z "$short" ] ||
      printf 'deploy: warning: %s: it stops the gates still running at its bound, unjudged, and the drain still ends well\n' "$short" >&2
    say "draining spawn-integrate: no new gate starts; waiting up to $drain_secs s (SPAWN_DEPLOY_DRAIN_SECS) for the running gates to record their verdicts"
    timeout --kill-after=30 "$drain_secs" "$live/bin/spawn" integrate --drain 2>&1 | sed 's/^/deploy:   /' || code=$?
    case $code in
    0)
      if [ -z "$short" ]; then
        say "drained: every gate that was running recorded its verdict"
      else
        say "the drain ended, by the integrator's own bound or with every gate judged (an integrator.drain_expired record names the gates it stopped): $short"
      fi
      ;;
    124 | 137) say "the drain reached its bound ($drain_secs s): the gates still running stop with the integrator, unjudged" ;;
    *) say "the drain failed (exit $code): stopping the integrator as before; its running gates are lost" ;;
    esac
  else
    say "the installed binary cannot drain (no \`spawn integrate --drain\`): stopping the integrator; its running gates are lost"
  fi
  stop_unit_now
}

# complete_pending: finish a deploy that pushed main but did not record
# `spawn mission moved` (it died in between). Run with the integrator
# stopped. $pending holds "<main it replaced> <deployed head>".
complete_pending() {
  [ -f "$pending" ] || return 0
  local from to main moved
  read -r from to <"$pending" || true
  [[ $from =~ ^[0-9a-f]{40}$ && $to =~ ^[0-9a-f]{40}$ ]] ||
    die "$pending does not hold two commits; read it and remove it by hand"
  main=$(git --git-dir="$missions" rev-parse main)
  if [ "$main" = "$to" ]; then
    moved=$("$live/bin/spawn" mission moved --source "$missions" --from "$from" --to "$to") ||
      die "spawn mission moved --from $from --to $to failed; $pending stays for the next deploy"
    rm -f "$pending"
    say "completed the pending deploy: main $from -> $to; $(printf '%s' "$moved" | jq -r '.missions') mission(s) took it as baseline"
  elif [ "$main" = "$from" ]; then
    # It died before its push landed: nothing to record.
    rm -f "$pending"
    say "the pending deploy of $to never moved main (still $from); dropped it"
  else
    die "a deploy of $from -> $to is pending, but the missions main is $main; record it by hand (spawn mission moved --source $missions --from <old> --to <new>) and remove $pending"
  fi
}

# The tasks the landing cutover reads (header, "The landing cutover"):
# `landing`, with no accepted verdict on their candidate that names its
# project. Kept as one heredoc: integrate/database_tests.rs runs this very
# text against a database.
landing_cutover_sql=$(cat <<'CUTOVER_SQL'
select t.id, m.sources ->> 0, t.candidate
  from mission_tasks t join mission_missions m on m.id = t.mission_id
 where t.state = 'landing' and t.candidate is not null and m.sources ->> 0 is not null
   and not exists (
         select 1 from spawn_events e
          where e.session_id = 'session_control' and e.event_name = 'control.recorded'
            and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
            and e.kind -> 'detail' -> 'record' ->> 'id' = t.id::text
            and e.kind -> 'detail' -> 'record' ->> 'verdict' = 'accepted'
            and e.kind -> 'detail' -> 'record' ->> 'candidate' = t.candidate
            and (e.kind -> 'detail' -> 'record') ? 'project')
 order by t.id
CUTOVER_SQL
)

# remote_main_holds <source> <commit>: whether <commit> is in the history of
# the refs/heads/main of a <source> this host cannot read as a directory
# (R4): main is fetched into a scratch bare repository (commits and trees
# only, where the server filters) and its commits are listed. Membership,
# not `merge-base --is-ancestor`, which exits 128 for a commit the source
# never received (a candidate not pushed yet) just as for a failure.
# 0: under main; 1: not in main's history; 2: main could not be fetched or
# listed, so nothing is known. The scratch directory is removed on every
# return, and by on_exit if the deploy dies inside.
cutover_dir=""
remote_main_holds() {
  local source=$1 commit=$2 status=2 found=0
  cutover_dir=$(mktemp -d "${TMPDIR:-/tmp}/spawn-cutover.XXXXXX") || return 2
  if git init -q --bare "$cutover_dir/main.git" &&
    { git -C "$cutover_dir/main.git" fetch -q --no-tags --filter=blob:none -- "$source" refs/heads/main 2>/dev/null </dev/null ||
      git -C "$cutover_dir/main.git" fetch -q --no-tags -- "$source" refs/heads/main </dev/null; } &&
    git -C "$cutover_dir/main.git" rev-list FETCH_HEAD >"$cutover_dir/history"; then
    grep -Fxq -- "$commit" "$cutover_dir/history" || found=$?
    case $found in
      0) status=0 ;;
      1) status=1 ;;
    esac
  fi
  rm -rf "$cutover_dir"
  cutover_dir=""
  return "$status"
}

# check_landing_cutover: stop the deploy while a landing the running binary
# pushed under an acceptance without its project is not recorded yet
# (header, "The landing cutover"). Run with the integrator stopped and the
# schema migrated, before the install.
check_landing_cutover() {
  local rows task source candidate main held
  rows=$(deploy_with_db env PGOPTIONS='-c default_transaction_read_only=on' \
    psql -XAtq -v ON_ERROR_STOP=1 -F $'\t' -c "$landing_cutover_sql") ||
    die "could not read the landing tasks for the landing cutover (#363); nothing was installed"
  while IFS=$'\t' read -r task source candidate; do
    [ -n "$task" ] || continue
    main=$(git ls-remote --heads -- "$source" refs/heads/main | awk -F '\t' '$2 == "refs/heads/main" { print $1 }') ||
      die "task $task is landing on $source, whose main cannot be read for the landing cutover (#363); nothing was installed"
    held=1
    if [ "$main" = "$candidate" ]; then
      held=0
    elif [ -n "$main" ] && [ -d "$source" ]; then
      held=0
      git --git-dir="$source" merge-base --is-ancestor "$candidate" "$main" 2>/dev/null || held=$?
    elif [ -n "$main" ]; then
      # A remote source: main fetched here, never skipped (R4). What cannot
      # be read stops the deploy rather than passing as "not landed".
      held=0
      remote_main_holds "$source" "$candidate" || held=$?
      [ "$held" -ne 2 ] ||
        die "task $task is landing on $source, whose main $main could not be fetched to tell whether its candidate $candidate is already on it, for the landing cutover (#363); nothing was installed"
    fi
    if [ "$held" -eq 0 ]; then
      die "task $task is landing on $source with its candidate $candidate on main already, pushed under an acceptance without its project (from before #363) and not recorded yet: nothing was installed; the services restart on the running binary, which records it at its next pass; then deploy again"
    fi
  done <<<"$rows"
}

# install_build: the staged binaries and UI become the live ones. The copies
# they replace become spawn.prev, spawn-hc.prev, spawn-node-gateway.prev and
# web.prev, unless the live copy already is this build (a deploy run again):
# then the rollback copies stay. First installs of spawn-hc or the node
# gateway have nothing to keep. A gateway binary that changed sets
# gateway_changed (its restart, step 8).
gateway_changed=0
install_build() {
  if cmp -s "$live/bin/spawn.staged" "$live/bin/spawn"; then
    rm -f "$live/bin/spawn.staged"
  else
    cp "$live/bin/spawn" "$live/bin/spawn.prev"
    mv "$live/bin/spawn.staged" "$live/bin/spawn"
  fi
  if [ -f "$live/bin/spawn-hc" ] &&
    cmp -s "$live/bin/spawn-hc.staged" "$live/bin/spawn-hc"; then
    rm -f "$live/bin/spawn-hc.staged"
  else
    [ ! -f "$live/bin/spawn-hc" ] || cp "$live/bin/spawn-hc" "$live/bin/spawn-hc.prev"
    mv "$live/bin/spawn-hc.staged" "$live/bin/spawn-hc"
  fi
  if [ -f "$live/bin/spawn-node-gateway" ] &&
    cmp -s "$live/bin/spawn-node-gateway.staged" "$live/bin/spawn-node-gateway"; then
    rm -f "$live/bin/spawn-node-gateway.staged"
  else
    [ ! -f "$live/bin/spawn-node-gateway" ] || cp "$live/bin/spawn-node-gateway" "$live/bin/spawn-node-gateway.prev"
    mv "$live/bin/spawn-node-gateway.staged" "$live/bin/spawn-node-gateway"
    gateway_changed=1
  fi
  if [ -d "$live/web" ] && diff -rq "$live/web.staged" "$live/web" >/dev/null; then
    rm -rf "$live/web.staged"
  else
    rm -rf "$live/web.prev"
    [ ! -d "$live/web" ] || mv "$live/web" "$live/web.prev"
    mv "$live/web.staged" "$live/web"
  fi
  say "installed $("$live/bin/spawn" version 2>/dev/null || echo "$head") and the UI"
}

if [ -f "$pending" ]; then
  say "a deploy is pending ($(cat "$pending")); completing it"
  # R5-3: a pending left by an interrupted first rollout can have neither a
  # CAS-capable live binary (still the pre-CAS install) nor spawn.staged
  # (removed by the prior run's exit trap). Build the pending head's CAS
  # binary into spawn.staged first; hold_landings now then resolves it via
  # hold_bin. When a CAS binary already exists (the common case: the prior
  # run installed the new live binary before writing pending), nothing builds.
  if ! hold_bin >/dev/null 2>&1; then
    stage_pending_cas_binary
  fi
  hold_landings now
  stopped=1 completing_at_start=1
  stop_integrator now
  complete_pending
  systemctl --user start spawn-integrate
  stopped=0 completing_at_start=0
fi

[ -z "$(git status --porcelain --untracked-files=no)" ] || die "the tree has uncommitted changes"
head=$(git rev-parse HEAD)
old=$(git --git-dir="$missions" rev-parse main)
if [ -n "$on_main" ]; then
  # Main as a gate accepted it (see the header, --main): the store says so.
  [ "$old" = "$head" ] || die "the missions main is $old, not HEAD $head: --main deploys the missions main itself"
  # R10-1: the main landing read uses the startup-validated environment.
  main_landing=$(run_with_spawn_env "$live/bin/spawn" mission landing --source "$missions") ||
    die "could not read main's landing from the store (above)"
  [ "$(printf '%s' "$main_landing" | jq -r '.main')" = "$head" ] ||
    die "the missions main moved since HEAD was read: deploy again"
  landing_record=$(printf '%s' "$main_landing" | jq -r '.landing.record // empty')
  [ -n "$landing_record" ] ||
    die "no gate-accepted landing of $head on $missions in the store (a task.landed, or a source.moved with verdict accepted): deploy it with a verdict file"
  say "HEAD $head is main, landed by $landing_record (event $(printf '%s' "$main_landing" | jq -r '.landing.event'), $(printf '%s' "$main_landing" | jq -r 'if .landing.task != null then "task \(.landing.task)" else "request \(.landing.request)" end')): no push, no move to record"
elif [ -n "$landed" ]; then
  # The owner's gated push landed HEAD (see the header): main moved already.
  state=$(field state) || die "$verdict_file holds no push state"
  [ "$state" = applied ] || die "the owner's push is $state, not applied"
  [ "$(outcome_field type)" = source.moved ] || die "$verdict_file's outcome is no source.moved"
  [ "$(outcome_field verdict)" = accepted ] ||
    die "the owner's push landed without a gate's acceptance (verdict $(outcome_field verdict || echo none)): deploy with a verdict file"
  moved_source=$(outcome_field source) || die "$verdict_file's outcome names no source"
  [ "$(readlink -f "$moved_source")" = "$(readlink -f "$missions")" ] ||
    die "the owner's push landed on $moved_source, not on $missions"
  landed_to=$(outcome_field to) || die "$verdict_file's outcome names no commit"
  [ "$landed_to" = "$head" ] || die "the owner's push landed $landed_to, HEAD is $head: check it out (git merge --ff-only $landed_to)"
  [ "$old" = "$head" ] ||
    die "the missions main is $old, not the landed $head: main moved since the landing; push and deploy again"
  say "HEAD $head landed by the owner's gated push (request $(jq -r '.request // "?"' "$verdict_file")): no push, no move to record"
else
  verdict=$(field verdict) || die "$verdict_file holds no verdict"
  candidate=$(field candidate) || die "$verdict_file names no candidate: run the gate again"
  base=$(field base) || die "$verdict_file names no base: run the gate again"
  [ "$verdict" = accepted ] || die "the gate's verdict is $verdict, not accepted"
  [ "$candidate" = "$head" ] || die "the verdict is for $candidate, HEAD is $head"
  [ "$base" = "$old" ] || die "the verdict judged against $base, the missions main is $old: run the gate again"
fi
git cat-file -e "$old^{commit}" 2>/dev/null || git fetch -q "$missions" main
git merge-base --is-ancestor "$old" "$head" ||
  die "HEAD does not contain the missions main $old: merge it first"
# The UI build runs the tools in the checkout's web/node_modules. A commit
# that tracks files under a node_modules/ would put its own in their place
# (git overwrites ignored files on checkout), so such a commit is refused.
tracked_modules=$(git ls-tree -r --name-only "$head" | grep -E '(^|/)node_modules/' | head -n 3) || true
[ -z "$tracked_modules" ] ||
  die "HEAD tracks files under node_modules/ ($(printf '%s' "$tracked_modules" | tr '\n' ' ')...): remove them from the commit"

dump=$live/backups/spawn-$(date +%Y%m%d-%H%M%S).dump
# R14 P1-7: deploy_with_db routes the startup-resolved URL through the
# --db-exec parser so the password never appears in pg_dump's argv (it goes
# via PGPASSWORD) and the URL is normalized with -w. The URL itself was
# resolved once by load_checked_env_file (credential file preferred).
deploy_with_db pg_dump -Fc -f "$dump"
say "backup $dump ($(stat -c %s "$dump") bytes)"

# The build: an export of HEAD (untracked and ignored files in the checkout
# stay out), with fresh mtimes so cargo never takes an older build in the
# persistent target directory for this commit's, in the sandbox.
rm -rf "$export_dir"
mkdir -m 700 "$export_dir"
git archive "$head" | tar -x -m -C "$export_dir"
node_modules=$(readlink -f "$repo/web/node_modules") ||
  die "no web/node_modules in $repo: install the UI's dependencies"
[ -d "$node_modules" ] || die "no web/node_modules in $repo: install the UI's dependencies"
ln -s "$node_modules" "$export_dir/web/node_modules"
# The controller for HEAD (deploy/controller.sh) is built only after the
# release build below has produced spawn-gate: its build takes the gate
# binary as the optional fifth argument and installs bin/spawn-gate. It is
# made current with the switch after install. The build refuses a
# node_modules installed from another lockfile than HEAD's.
sandbox_rw "$export_dir" "$target"
sandbox_ro "$node_modules"
sandbox_env CARGO_TARGET_DIR "$target"
# R2 P1#7: stamp the deployed commit's short SHA into every built binary.
# The build is a `git archive` export with no `.git`, so spawn-core's
# build.rs cannot fall back to `git rev-parse` inside the sandbox; the
# server-error records and alert text carry this SHA as `build_sha`.
sandbox_env SPAWN_BUILD_SHA "$(git rev-parse --short=12 "$head")"
# A target-less `cargo fetch --locked` downloads every platform's crates (the
# host release build fetches only the host target's): listenfd pulls uuid and
# winapi only under cfg(windows), so the gate's offline
# `cargo tree --target all` (crates/spawn-postgres/tests/env_boundary_guard.rs)
# fails on a crate another target needs. This runs on the host, not in
# sandbox_run: that sandbox unshares the network, forces CARGO_NET_OFFLINE=true
# and binds the real registry read-only, so a fetch inside it could not
# download; it populates the same CARGO_HOME the sandbox below binds.
say "fetching every target's crates (cargo fetch --locked)"
( cd "$export_dir" && cargo fetch --locked -q )
sandbox_run "$export_dir" cargo build --release -q
# The UI is built from the same commit and served from the live directory,
# so edits in the checkout never reach the served UI before a deploy. Vite
# loads its config without writing it into node_modules (read-only here),
# and only the protected vite.config.ts: named explicitly, so a
# vite.config.js or .mjs in the tree is never looked for (its postcss
# config is inline for the same reason).
# ADR-003 Finding 7: the Rust-to-web contract test runs on this build path
# too, not only in the owner gate (rsi/scenarios/check-web.sh runs the
# whole web suite). It pins the live-topic graph against the Rust event
# names, control-record kinds and board reads; a drift that passes tsc and
# Vite fails the deploy here. Node strips the test's types itself
# (Node 22.23+, the same requirement check-web.sh documents).
sandbox_run "$export_dir/web" sh -c 'node --test test/liveTopics.test.ts &&
  ./node_modules/.bin/tsc --noEmit &&
  ./node_modules/.bin/vite build --config vite.config.ts --configLoader runner --logLevel warn --outDir "$1" --emptyOutDir' \
  sh "$export_dir/web-dist"
# Staged, not installed: the live binary and UI change only once every
# step before the push has passed (init-db runs the staged binary).
cp "$target/release/spawn" "$live/bin/spawn.staged"
cp "$target/release/spawn-hc" "$live/bin/spawn-hc.staged"
cp "$target/release/spawn-node-gateway" "$live/bin/spawn-node-gateway.staged"
# The workspace release build also produces spawn-gate (a default workspace
# binary). Verify it before assembling the controller revision: the
# controller's bin/spawn-gate is what gate.sh resolves first on this host
# and what the remote controller tarball packs.
gate_bin="$target/release/spawn-gate"
[ -f "$gate_bin" ] && [ -x "$gate_bin" ] ||
  die "the release build did not produce an executable spawn-gate at $gate_bin"
# Publish the controller generation BEFORE stopping the integrator. build
# only writes a fresh read-only generation directory (the primary
# spawn-<head>, or a content-addressed spawn-<head>-<gate8> generation for
# a same-commit rebuild) and prints its path; it never renames or mutates
# the directory the live spawn symlink points at, so gates and the
# integrator keep running on the old generation until the cutover activate
# below flips the pointer with one atomic symlink rename (Codex R3 P1 #2).
# SPAWN_CONTROLLER_PIN_PID stamps the build->activate pin markers with this
# long-lived deploy PID: a concurrent gc keeps the published generation
# until the activate below clears the markers (Codex R4 P1 #1).
controller_dir=$(SPAWN_CONTROLLER_PIN_PID=$$ bash "$repo/deploy/controller.sh" build spawn \
  "$(git rev-parse --absolute-git-dir)" "$head" "$node_modules" "$gate_bin")
[ -n "$controller_dir" ] && [ -f "$controller_dir/.controller" ] ||
  die "controller build did not print a built controller directory"
rm -rf "$live/web.staged"
cp -r "$export_dir/web-dist" "$live/web.staged"

# No landing from here to the deploy's end (released on exit).
hold_landings
# From here on, a failure must not leave the integrator stopped (on_exit).
stopped=1
stop_integrator
# The integrator may have landed between the check above and its stop.
[ "$(git --git-dir="$missions" rev-parse main)" = "$old" ] ||
  die "the missions main moved during the deploy: run the gate on the new main and deploy again"
"$live/bin/spawn.staged" init-db >/dev/null
check_landing_cutover
install_build
# What the integrator (restarted below) and the maintenance timer read: the
# gate, the scenarios, the backlog. The pointer flips to the generation the
# pre-stop build published, with the atomic activate symlink swap, while the
# integrator is stopped, so no gate of this host runs across it. activate
# also runs the generation-aware cleanup (the previous target becomes
# spawn.prev and is retained). The same deploy PID owns the pin markers the
# build wrote; activate clears that generation's markers after the swap.
SPAWN_CONTROLLER_PIN_PID=$$ bash "$repo/deploy/controller.sh" activate spawn "$controller_dir"
controller_activated=1
if [ "$old" != "$head" ]; then
  # Written before the push, removed once the missions took the new main:
  # a deploy that dies in between is completed by on_exit or the next deploy.
  printf '%s %s\n' "$old" "$head" >"$pending.tmp"
  mv "$pending.tmp" "$pending"
  git push -q "$missions" "$head:refs/heads/main"
  moved=$("$live/bin/spawn" mission moved --source "$missions" --from "$old" --to "$head")
  rm -f "$pending"
  say "main $old -> $head; $(printf '%s' "$moved" | jq -r '.missions') mission(s) took it as baseline"
fi
# The units (step 7), from the controller just switched to HEAD's, before
# the services restart on them.
if [ "$edge_mode" = go-uds ]; then
  check_phase2_cutover "$live/controllers/spawn/deploy/systemd" ||
    die "the deploy is live at $head, but deployed Phase 2 units failed cutover precheck"
fi
units_status=0
units_out=$(SPAWN_DEPLOY_EDGE_MODE="$edge_mode" bash "$repo/deploy/sync-units.sh" --apply "$live/controllers/spawn/deploy/systemd") || units_status=$?
[ -z "$units_out" ] || printf '%s\n' "$units_out" | sed 's/^/deploy: /'
[ "$units_status" = 0 ] ||
  die "the deploy is live at $head, but its systemd units are not all installed (above): deploy/sync-units.sh --check"
restart
stopped=0
say "restarted; live at $head"

# warm_base_cache: the gate's base phase for the new main, run now in the
# background (scripts/rsi/gate.sh --base-only), so the next gates judged
# against it (the integrator's, the owner's) take their base results from
# the cache instead of 30-60 minutes of base runs. The same key those gates
# compute: the controller's gate and scenarios, and the integrator's own
# gate environment (the variables gate.rs passes the gate), from the file
# the running integrator writes at its start ($SPAWN_GATE_ENV_FILE in its
# unit, ~/.config/spawn/gate-env, 0600, /proc/<pid>/environ's format with
# its pid first; the integrator is not dumpable, so its environ is not
# readable), and never from a command line, as its database URL must not
# be. A file whose pid is not the integrator's running MainPID (an older
# integrator's, or one not written yet after the restart above) is waited
# for up to 30 s, then the cache is not warmed. With a server of the gate's own
# (SPAWN_GATE_PG_IMAGE or SPAWN_GATE_PG_BIN) it does not get the shared
# SPAWN_TEST_DATABASE_URL; without one it gets it only when its server is
# not the owner's (by text; the integrator also asks the servers), and its
# base runs share that server with whatever else uses it, the integrator's
# next gate included. It never delays or fails the
# deploy: it runs in a session of its own, with the deploy's lock closed,
# and anything that keeps it from starting is said and skipped. A gate that
# starts meanwhile waits on the per-key lock for what it is running, and
# judges the rest itself; results are written whole or not at all. The log
# is $live/gate-warm/<head>.log (logs older than a week go).
warm_base_cache() {
  local pid controller log assignment name keep=() cached host_jobs="" slots_dir
  controller=$(readlink -f "$live/controllers/spawn") && [ -f "$controller/scripts/rsi/gate.sh" ] || {
    say "base cache: no controller at $live/controllers/spawn; not warmed"
    return 0
  }
  pid=$(systemctl --user show -p MainPID --value spawn-integrate 2>/dev/null) || pid=""
  if ! [[ $pid =~ ^[1-9][0-9]*$ ]]; then
    say "base cache: spawn-integrate is not running; not warmed"
    return 0
  fi
  local env_file=${SPAWN_GATE_ENV_FILE:-$HOME/.config/spawn/gate-env} first="" waited=0
  while :; do
    first=""
    [ -r "$env_file" ] && IFS= read -r -d '' first <"$env_file" || true
    [ "$first" != "SPAWN_INTEGRATE_PID=$pid" ] || break
    if [ "$waited" -ge 30 ]; then
      say "base cache: $env_file is not the running integrator's (pid $pid; is SPAWN_GATE_ENV_FILE in its unit?); not warmed"
      return 0
    fi
    sleep 1
    waited=$((waited + 1))
  done
  # shellcheck source=scripts/pg-url.sh
  . "$controller/scripts/pg-url.sh"
  local own="" test_url="" home=$HOME
  # shellcheck source=deploy/gate-env.sh
  . "$repo/deploy/gate-env.sh"
  gate_env_read "$env_file"
  if [ -z "$own" ] && [ -n "$test_url" ]; then
    local owner_server="" test_server=""
    pg_url_parse "${SPAWN_DATABASE_URL-}" && owner_server="$pg_url_host:$pg_url_port"
    pg_url_parse "$test_url" && test_server="$pg_url_host:$pg_url_port"
    if [ -n "$test_server" ] && [ "$test_server" != "$owner_server" ]; then
      keep+=("SPAWN_TEST_DATABASE_URL=$test_url")
    fi
  fi
  # The host's scenario budget, stated once for every gate on this host: the
  # integrator's own value, when its gate environment names one. The gates
  # only read $home/.cache/spawn/gate-slots/host_jobs (scripts/rsi/gate.sh,
  # "Host scenario slots"), so the number no longer depends on what
  # SPAWN_GATE_JOBS happens to be for a hand-run gate, and a gate started
  # with a larger value cannot exceed it. No value in the environment: the
  # file is left as it is, never removed (the owner may have set one).
  for assignment in "${keep[@]}"; do
    case $assignment in SPAWN_GATE_HOST_JOBS=*) host_jobs=${assignment#*=} ;; esac
  done
  if [[ $host_jobs =~ ^[1-9][0-9]*$ ]]; then
    slots_dir=$home/.cache/spawn/gate-slots
    if mkdir -p "$slots_dir" && chmod 700 "$slots_dir" 2>/dev/null &&
      printf '%s\n' "$host_jobs" >"$slots_dir/host_jobs.new" &&
      mv -f "$slots_dir/host_jobs.new" "$slots_dir/host_jobs"; then
      say "host scenario slots: $host_jobs (stated in $slots_dir/host_jobs)"
    else
      say "host scenario slots: could not write $slots_dir/host_jobs; gates fall back to SPAWN_GATE_HOST_JOBS"
    fi
  fi
  mkdir -p "$live/gate-warm"
  find "$live/gate-warm" -maxdepth 1 -name '*.log' -type f -mtime +7 -delete 2>/dev/null || true
  log=$live/gate-warm/$head.log
  # A unit of its own (deploy/detach.sh): a deploy run by a oneshot unit
  # (deploy/on-landing.sh) would otherwise take it down as it exits. The
  # integrator's gate environment goes through a file, never argv. No setsid
  # in front: a unit's main process already leads its own session, and
  # setsid then forks and its parent exits at once, so systemd stops the
  # unit and kills the warm-up before gate.sh says a word (every deploy's
  # warm-up from cb88b709 to here: a log of one line, the next gate cold).
  local unit=spawn-warm-base-${head:0:12}-$$ assignments=$live/gate-warm/$head.$$.env
  if detach_assignments "$assignments" "${keep[@]}" &&
    echo "deploy: base-only gate of $head, started $(date -Is) as $unit" >>"$log" &&
    detach_start "$unit" "$log" "$assignments" \
      sh "$controller/scripts/rsi/gate.sh" --base-only "$missions" "$head" "$controller/rsi/scenarios"; then
    rm -f "$assignments"
    cached=${home}/.cache/spawn/gate-base
    say "base cache: warming it for $head in the unit $unit, with ${own:-the shared test server}: log $log, results in $cached"
    return 0
  fi
  rm -f "$assignments"
  (
    exec 8>&- 9>&- </dev/null >>"$log" 2>&1
    # Nor anything else the deploy's caller left open (a pipe it reads to
    # its end would wait for the warm-up). 255 is bash's own, close-on-exec.
    local fd
    for fd in /proc/"$BASHPID"/fd/*; do
      fd=${fd##*/}
      case $fd in
      0 | 1 | 2 | 255) ;;
      *) eval "exec $fd>&-" 2>/dev/null || true ;;
      esac
    done
    # The integrator's gate environment, and nothing else of the deploy's.
    for name in $(compgen -e); do unset "$name" 2>/dev/null || true; done
    for assignment in "${keep[@]}"; do export "$assignment"; done
    echo "deploy: base-only gate of $head, started $(date -Is)"
    exec setsid sh "$controller/scripts/rsi/gate.sh" --base-only "$missions" "$head" "$controller/rsi/scenarios"
  ) &
  cached=${home}/.cache/spawn/gate-base
  say "base cache: warming it for $head in the background (pid $!), with ${own:-the shared test server}: log $log, results in $cached"
}
warm_base_cache || say "base cache: not warmed (above)"
# The storage reading's script (objective 180): the loop runs it from beside
# its binary, once a day; nothing to restart.
if ! cmp -s "$export_dir/scripts/storage-extents.py" "$live/bin/storage-extents.py"; then
  install -m 644 "$export_dir/scripts/storage-extents.py" "$live/bin/storage-extents.py"
  say "installed storage-extents.py"
fi
# The value collector (scripts/redact/secret-values.py, issue 98: Keep first): installed beside
# the binary as above. The push scan's copy ($SPAWN_DEPLOY_SCANNER_DIR, default /var/tmp/spawn,
# beside secret-scan.sh) is replaced by a rename when it differs, never created on a host without
# one. The root-owned copy the redaction and the store's file scan load ($SPAWN_DEPLOY_REDACT_DIR,
# default /usr/local/lib/spawn/redact) is only compared: a deploy runs as the owner's user, so a
# difference is said with the command that installs it. Only the install beside the binary can
# stop the deploy (as storage-extents.py's can); the other two are said, never fatal.
collector=$export_dir/scripts/redact/secret-values.py
emitter=$export_dir/scripts/redact/emit-locations.py
if [ -f "$collector" ]; then
  if ! cmp -s "$collector" "$live/bin/secret-values.py"; then
    install -m 644 "$collector" "$live/bin/secret-values.py"
    say "installed secret-values.py"
  fi
  if [ -f "$emitter" ] && ! cmp -s "$emitter" "$live/bin/emit-locations.py"; then
    install -m 755 "$emitter" "$live/bin/emit-locations.py"
    say "installed emit-locations.py"
  fi
  if ! python3 -I -B -c 'import ast, sys; [ast.parse(open(p, "rb").read(), filename=p) for p in sys.argv[1:]]' \
    "$live/bin/secret-values.py" "$live/bin/emit-locations.py" >/dev/null 2>&1; then
    echo "deploy: installed redact scripts in $live/bin failed python3 syntax check" >&2
    exit 1
  fi
  scanner_dir=${SPAWN_DEPLOY_SCANNER_DIR-/var/tmp/spawn}
  if [ -f "$scanner_dir/secret-values.py" ] && ! cmp -s "$collector" "$scanner_dir/secret-values.py"; then
    if install -m 600 "$collector" "$scanner_dir/.secret-values.py.new" &&
      mv -f "$scanner_dir/.secret-values.py.new" "$scanner_dir/secret-values.py"; then
      say "installed secret-values.py for the push scan in $scanner_dir"
    else
      say "the push scan's secret-values.py in $scanner_dir was not replaced (above)"
    fi
  fi
  redact_dir=${SPAWN_DEPLOY_REDACT_DIR-/usr/local/lib/spawn/redact}
  if [ -f "$redact_dir/secret-values.py" ] && ! cmp -s "$collector" "$redact_dir/secret-values.py"; then
    say "$redact_dir/secret-values.py differs from the deployed collector; as root: install -m 644 $live/bin/secret-values.py $redact_dir/secret-values.py"
  fi
  if [ -f "$emitter" ]; then
    if [ -f "$redact_dir/emit-locations.py" ]; then
      if ! cmp -s "$emitter" "$redact_dir/emit-locations.py"; then
        say "$redact_dir/emit-locations.py differs from the deployed emitter; as root: install -m 755 $live/bin/emit-locations.py $redact_dir/emit-locations.py"
      fi
    elif [ -d "$redact_dir" ]; then
      say "$redact_dir/emit-locations.py is missing (fallback uses secret-values.py / $live/bin); as root: install -m 755 $live/bin/emit-locations.py $redact_dir/emit-locations.py"
    fi
  fi
fi
# The relays run from the live bin directory too; restart one only when its
# script or its unit (step 7) changed, so a deploy does not drop engines'
# model calls needlessly.
# Last, so a relay cannot stop the deploy halfway. A relay whose unit is not
# installed (systemctl exit 5) gets its script and nothing else.
relays_failed=0
for relay in jev-relay model-relay; do
  what=$relay.py
  if cmp -s "$export_dir/scripts/$relay.py" "$live/bin/$relay.py"; then
    [ "$edge_mode" != go-uds ] || [ "$relay" != jev-relay ] || continue
    grep -qxF "units: installed spawn-$relay.service" <<<"$units_out" || continue
    what="its unit spawn-$relay.service"
  else
    install -m 755 "$export_dir/scripts/$relay.py" "$live/bin/$relay.py"
  fi
  [ "$edge_mode" != go-uds ] || [ "$relay" != jev-relay ] || continue
  relay_status=0
  systemctl --user try-restart "spawn-$relay" || relay_status=$?
  case $relay_status in
  0) say "installed $what" ;;
  5) say "installed $what (unit spawn-$relay is not installed: nothing restarted)" ;;
  *)
    printf 'deploy: installed %s, but restarting spawn-%s failed (exit %s): systemctl --user status spawn-%s\n' \
      "$what" "$relay" "$relay_status" "$relay" >&2
    relays_failed=1
    ;;
  esac
done
# The node gateway runs from $live/bin too: restarted only when its binary
# (install_build) or its unit (step 7) changed, never with the services
# above (and skipped when SPAWN_DEPLOY_EDGE_MODE=go-uds, where spawn-node-gw
# serves :18096). A host that has not installed its unit (systemctl exit 5)
# keeps the binary and restarts nothing.
gw_what=""
if [ "$edge_mode" = legacy ]; then
  if [ "$gateway_changed" = 1 ]; then
    gw_what=spawn-node-gateway
  elif grep -qxF "units: installed spawn-node-gateway.service" <<<"$units_out"; then
    gw_what="its unit spawn-node-gateway.service"
  fi
fi
if [ -n "$gw_what" ]; then
  gw_status=0
  systemctl --user try-restart spawn-node-gateway || gw_status=$?
  case $gw_status in
  0) say "installed $gw_what (spawn-node-gateway restarted)" ;;
  5) say "installed $gw_what (unit spawn-node-gateway is not installed: nothing restarted)" ;;
  *)
    printf 'deploy: installed %s, but restarting spawn-node-gateway failed (exit %s): systemctl --user status spawn-node-gateway\n' \
      "$gw_what" "$gw_status" >&2
    relays_failed=1
    ;;
  esac
fi
[ "$relays_failed" = 0 ] || die "the deploy is live at $head, but a relay or the node gateway did not restart (above)"
