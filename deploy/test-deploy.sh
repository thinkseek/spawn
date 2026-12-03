#!/usr/bin/env bash
# deploy.sh end to end against a fake live directory; the live fleet is never
# touched.
#
#   deploy/test-deploy.sh
#
# The fake live directory ($SPAWN_LIVE) holds a bare missions repo whose main
# is HEAD~1, a spawn.env naming a throwaway database created on the test
# server (~/.config/spawn/test-database.url, never printed) and dropped at the
# end, and a bin/ with a stand-in `spawn` that the deploy replaces with the
# real build. A fake `systemctl` first in PATH only logs; a `git` wrapper
# breaks a deploy right after its push. The deploy runs from a clone of HEAD
# (commit first) with untracked files planted in it, and builds into the
# real deploy target directory (~/.cache/spawn/deploy-target, incremental;
# SPAWN_DEPLOY_TARGET names another).
#
# Covered: the disk guard; the deploy lock; a HEAD tracking files under
# node_modules/ is refused; the sandbox has no network and no $HOME; an
# untracked file in the checkout reaches neither the binary nor the UI; a
# committed web/vite.config.js or web/postcss.config.js is never run; a
# failure before the install leaves the live binary, UI and rollback copies
# alone; a deploy killed after its push leaves deploy.pending and the next
# deploy completes it; the controller becomes HEAD's tree with the install
# (with the UI's node_modules, without the checkout's untracked files), and
# not before it; a relay unit that is not installed does not stop a
# deploy; the node gateway's binary is built, staged and installed with
# spawn's (no .prev on its first install), and try-restarted only when it
# changed (an absent unit, exit 5, does not stop a deploy; a failed restart
# fails it once live); a deploy run again keeps its rollback copies; a deploy failing
# after its push completes it on exit; a pending deploy that main has moved
# past stops the deploy; deploy/hold.sh holds the missions repo at its main,
# and the deploy releases that hold on success and on failure; --landed
# deploys a HEAD the owner's gated push already landed (no push, no move),
# and refuses an outcome that is not an accepted landing of HEAD on this
# missions repo, or a main that moved since; --main (deploy-on-landing, #54)
# deploys the missions main when the store holds a gate-accepted landing of
# it (a task.landed of a task of a mission on it), and refuses a HEAD that
# is not main, a main nothing landed, and one only a deploy's own move (no
# verdict) names; every deploy that held the lock records how it ended
# (deploy.finished: by owner or landing, ok, the reason without its URLs),
# and one refused by the lock records nothing; the drain
# (objective 037): a binary that can drain is drained before the stop, and
# the stop follows within the unit's restart delay; a binary that cannot is
# never asked (no --drain, no SIGUSR1); a binary whose gates run in units of
# their own (gate v2 step 2) is stopped with a plain `systemctl --user stop
# spawn-integrate` only: in units mode the integrator registers no SIGTERM
# drain handler (term_drains requires !units), so TERM ends it at once while
# the spawn-gate-* units survive and are adopted; the hold is sized
# effective_units_stop_secs+600 = max(SPAWN_DEPLOY_DRAIN_SECS,
# SPAWN_INTEGRATE_DRAIN_SECS+60, TimeoutStopUSec ceiling)+600 (defaults give
# 7860s; over 86400 dies naming every input), never SIGKILL-first, and the
# deploy says its gates keep running; if the strict MainPID/marker read drifts
# or the unit is inactive at the stop decision the deploy refuses before any
# stop/kill; a pending completion with an old pre-CAS pending name archives
# the checked-out HEAD (CAS-capable) and builds it into spawn.staged; the
# exit trap is best-effort (set +e, every cleanup guarded) so a failing rm
# still restarts the integrator and releases the hold via spawn.staged; a drain past SPAWN_DEPLOY_DRAIN_SECS
# or one that fails falls back to the stop and the deploy goes on, the
# owner's hold released; so does a drain that ignores TERM (timeout's
# --kill-after, status 137); an integrator whose own bound
# (SPAWN_INTEGRATE_DRAIN_SECS) is below the deploy's is warned about and is
# not said to have judged every gate; main moving during the drain stops
# the deploy, with the services restarted and the hold released; a pending
# deploy is completed after a plain stop, never a drain; an
# integrator not running is not asked; a bad SPAWN_DEPLOY_DRAIN_SECS is
# refused before anything is done, and says the owner's hold stays; the
# mirror (SPAWN_DEPLOY_MIRROR, a local
# bare repo): without one nothing is pushed or said; a mirror behind is
# fast-forwarded to the deployed main, after the restart and the hold's
# release, and gets no tag even with push.followTags set; a mirror that
# diverged keeps its main and the deploy names both
# commits; a mirror that is not there, and one that never answers (bounded
# by SPAWN_DEPLOY_MIRROR_SECS), are one line each; none of them changes the
# deploy's status; an empty value in the environment turns off the mirror
# spawn.env names; a deploy that failed publishes nothing, even with main
# moved; a bad SPAWN_DEPLOY_MIRROR_SECS is refused before anything is done;
# a mirror that carries a credential (in its URL, in the URL of the remote
# it names, or after url.*.insteadOf) is refused before anything is done,
# and the credential reaches neither the output nor any git command line;
# a spawn.env line that systemd's EnvironmentFile and the deploy's shell may
# read differently (not blank, a # comment or NAME=value; an `export` line,
# indented by spaces or a tab too; a line ending in CR; a # comment ending in
# a backslash; an unquoted value with whitespace or a shell metacharacter; a
# double-quoted value with $) is refused before anything is done, naming the
# file and line and none of the line's text.
#
# R2 (PR#333 Round 2) adds the hold-ownership state machine and the
# PID-stamped gate-mode reader: a manual operator hold with enough remaining
# bound is left in place and never released on a deploy's success or failure;
# one whose remaining bound cannot cover the drain need is refused before the
# integrator is touched; a deploy/hold.sh "owner gate " hold is renewed with
# an enlarged SPAWN_SOURCE_HOLD_SECS when its bound is short and released at
# exit; and FAKE_INTEGRATOR_PID together with a "<pid> children|units"
# gate-env.mode record decides drain vs the unit stop over the installed
# binary's usage marker.
#
# R3 (PR#333 Round 3) closes the six CR R2 P1s in this harness: the units
# decision is the STRICT whole-line "<MainPID> units" match against a numeric
# systemctl MainPID (a missing/zero MainPID, an unreadable marker, a stale
# pid or a "children" record all fail closed to exactly one --drain); the
# drain bound is capped at SPAWN_DEPLOY_DRAIN_SECS=85800 (85801 is refused at
# the bound check, drain=1 passes it and dies at the disk guard); the stop
# mode is decided once and a MainPID/marker flip before the stop refuses
# without any stop/kill; hold acquire/renew/release use the atomic CAS flags
# (--if-unheld on Case 1, --expect-hold <id> on every renewal and the exact-id
# exit release, with a renewed owner-gate hold released by its NEW id); and a
# pending-completion hold re-entering hold_landings in the same process keeps
# ownership and renews its own id atomically (covered by the targeted R3 fast
# harness, not by the long build loop here).
#
# TEST_DEPLOY_SCRIPT=<path> runs that deploy script instead of the
# checkout's deploy/deploy.sh (to show which checks fail without a fix).
set -euo pipefail

repo=$(git rev-parse --show-toplevel)
PROG=test-deploy
# shellcheck source=deploy/backup/lib.sh
. "$repo/deploy/backup/lib.sh"

failures=0
pass() { printf 'ok   %s\n' "$*"; }
fail() { printf 'FAIL %s\n' "$*"; failures=$((failures + 1)); }
check() { # check <description> <command...>
  local what=$1; shift
  if "$@"; then pass "$what"; else fail "$what"; fi
}

# Wait: preserve the existing header, set up scratch/guard_home unconditionally so the offline Phase 2 sandbox tests ALWAYS run without touching real host systemd or requiring PostgreSQL, and run the live-PG/Vite build end-to-end suite when test-database.url and web/node_modules exist.
scratch=$(mktemp -d "${TMPDIR:-/tmp}/spawn-deploy-test.XXXXXX")
db=""
cleanup() {
  pkill -f "$scratch/p2/" >/dev/null 2>&1 || true
  if [ -n "$db" ] && [ -n "${test_url-}" ]; then
    with_db "$test_url" psql -XAtq -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" >/dev/null 2>&1 || true
  fi
  # The controllers are read-only (deploy/controller.sh).
  chmod -R u+w "$scratch" 2>/dev/null || true
  rm -rf "$scratch"
}
trap cleanup EXIT

real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
export CARGO_HOME=${CARGO_HOME:-$real_home/.cargo} RUSTUP_HOME=${RUSTUP_HOME:-$real_home/.rustup}
fake_home=$scratch/home
mkdir -p "$fake_home/.config" "$fake_home/.cache" "$fake_home/.local/share"
export HOME=$fake_home XDG_CACHE_HOME=$fake_home/.cache XDG_CONFIG_HOME=$fake_home/.config \
  XDG_DATA_HOME=$fake_home/.local/share
export SPAWN_DEPLOY_SCANNER_DIR=$scratch/scanner SPAWN_DEPLOY_REDACT_DIR=$scratch/redact
live=$scratch/live
guard_home() {
  local gh_scratch gh_real gh_path gh_name
  [ -n "$scratch" ] && [ -n "$real_home" ] || {
    echo "test-deploy: refused: an empty scratch or home variable; nothing ran" >&2
    exit 2
  }
  gh_scratch=$(readlink -f -- "$scratch") && gh_real=$(readlink -f -- "$real_home") || {
    echo "test-deploy: refused: a path that does not resolve; nothing ran" >&2
    exit 2
  }
  for gh_name in HOME live XDG_CACHE_HOME XDG_CONFIG_HOME XDG_DATA_HOME; do
    eval "gh_path=\${$gh_name-}"
    [ -n "$gh_path" ] || {
      echo "test-deploy: refused: $gh_name is empty; nothing ran" >&2
      exit 2
    }
    gh_path=$(readlink -m -- "$gh_path")
    case $gh_path/ in "$gh_scratch"/*) ;; *)
      echo "test-deploy: refused: $gh_name $gh_path is not inside the scratch $gh_scratch; nothing ran" >&2
      exit 2
      ;;
    esac
    case $gh_path/ in "$gh_real"/*)
      echo "test-deploy: refused: $gh_name $gh_path is in the real home; nothing ran" >&2
      exit 2
      ;;
    esac
    case $gh_real/ in "$gh_path"/*)
      echo "test-deploy: refused: $gh_name $gh_path holds the real home; nothing ran" >&2
      exit 2
      ;;
    esac
  done
}
guard_home
guard_status=0
(HOME=$real_home; guard_home) 2>"$scratch/guard.err" || guard_status=$?
check "the guard refuses the real home (status $guard_status)" \
  bash -c '[ "$1" -eq 2 ] && grep -q "HOME .* is not inside the scratch" "$2"' _ "$guard_status" "$scratch/guard.err"

echo "== Phase 2 opt-in cutover, precheck & reversible rollback (offline sandbox)"
p2=$scratch/p2
p2_home=$p2/home p2_live=$p2/live p2_units=$p2/home/.config/systemd/user p2_runtime=$p2/runtime p2_bin=$p2/bin p2_state=$p2/state
mkdir -p "$p2_home/.config" "$p2_home/.cache" "$p2_home/.local/share" "$p2_units" "$p2_runtime/spawn" "$p2_live/bin" "$p2_bin" "$p2_state"
printf '#!/bin/sh\nexit 0\n' >"$p2_live/bin/spawn-node"
chmod 755 "$p2_live/bin/spawn-node"
P2_SYSTEMCTL_LOG=$p2/systemctl.log
P2_CORE_SOCK=$p2_runtime/spawn/core.sock
P2_CORE_PID=$p2/core.pid
# The fronts' addresses: free loopback ports (never a host's 8787, 18096 or
# 8790), and the out.sock of the sandbox's runtime directory. deploy.sh
# reads each from the units' drop-ins (p2_front_dropins), as it reads a
# host's; the mock starts its stand-ins from P2_* in its environment.
p2_ports=$(python3 -c '
import socket
held = [socket.socket() for _ in range(3)]
for s in held:
    s.bind(("127.0.0.1", 0))
print(" ".join(str(s.getsockname()[1]) for s in held))
')
read -r p2_serve_port p2_gw_port p2_jev_port <<<"$p2_ports"
P2_SERVE_ADDR=127.0.0.1:$p2_serve_port P2_GW_ADDR=127.0.0.1:$p2_gw_port P2_JEV_ADDR=127.0.0.1:$p2_jev_port
P2_OUT_SOCK=$p2_runtime/spawn/out.sock
# A stand-in front, started by the mock systemctl for each front service it
# restarts: it listens on a TCP address or a Unix socket and answers every
# request (200 for /, /healthz and /out/v1/health; or the status given
# third, for every path), for at most a minute.
P2_FRONT_PY=$p2/front.py
cat >"$P2_FRONT_PY" <<'EOF'
import os, socket, sys, time
kind, where = sys.argv[1], sys.argv[2]
every = {"200": "200 OK", "404": "404 Not Found"}.get(sys.argv[3]) if len(sys.argv) > 3 else None
deadline = time.time() + 60
if kind == "uds":
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        os.unlink(where)
    except FileNotFoundError:
        pass
    s.bind(where)
else:
    host, _, port = where.rpartition(":")
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    # The front stopped just before may still hold the port a moment.
    for attempt in range(100):
        try:
            s.bind((host, int(port)))
            break
        except OSError:
            if attempt == 99:
                raise
            time.sleep(0.05)
s.listen(16)
s.settimeout(0.5)
while time.time() < deadline:
    try:
        c, _ = s.accept()
    except socket.timeout:
        continue
    try:
        c.settimeout(2)
        words = c.recv(65536).split(b"\r\n", 1)[0].split(b" ")
        path = words[1].decode("latin-1") if len(words) > 1 else "/"
        status = every or ("200 OK" if path in ("/", "/healthz", "/out/v1/health") else "404 Not Found")
        c.sendall(("HTTP/1.1 %s\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}" % status).encode())
    except OSError:
        pass
    c.close()
EOF

# A stand-in core (`<core.sock> <pid file> <answers 1|0> <mode>`), started
# by the mock systemctl for spawn-core.service: it listens on a Unix socket
# and answers each request 200 (answers=1), or answers nothing, as
# spawn-core.socket holds the path while the core is not up (0), for at
# most 20s; its pid in <pid file> once its socket is where <mode> leaves
# it. <mode>: `link` binds as the core does (at `.core.sock.tmp.<pid>.0`,
# mode 0600, hard-linked to <core.sock>, the temporary name removed);
# `direct` binds <core.sock> itself, as spawn-core.socket does;
# `tmp-rogue` binds the temporary name alone, and a child process of its
# own binds <core.sock> and answers there; `link-replaced` and
# `direct-replaced` bind as `link` and `direct`, then a child removes
# <core.sock> and binds its own socket there; `inherited` binds <core.sock>
# in a socket manager that forks the core, which inherits the listening
# socket (the manager lives while the core does, so SO_PEERCRED names it,
# as it names systemd for spawn-core.socket's), and `inherited-replaced`
# has a child of the core replace it then. A child lives while the core
# does. A peer gone mid-request never ends either.
P2_CORE_PY=$p2/core.py
cat >"$P2_CORE_PY" <<'EOF'
import os, socket, sys, time
sock_path, pid_file, answers, mode = sys.argv[1], sys.argv[2], sys.argv[3] == "1", sys.argv[4]
time.sleep(0.25)
here = os.path.dirname(sock_path)
os.makedirs(here, exist_ok=True)
deadline = time.time() + 20
core = os.getpid()


def listen(path):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.bind(path)
    s.listen(4)
    s.settimeout(0.5)
    return s


def serve(s, alive):
    while alive() and time.time() < deadline:
        try:
            c, _ = s.accept()
        except socket.timeout:
            continue
        except OSError:
            return
        try:
            c.settimeout(2)
            c.recv(65536)
            c.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
        except OSError:
            pass
        c.close()


if mode.startswith("inherited"):
    s = listen(sock_path)
    manager_child = os.fork()
    if manager_child:
        os.waitpid(manager_child, 0)
        os._exit(0)
    core = os.getpid()
elif mode.startswith("direct"):
    s = listen(sock_path)
else:
    tmp = os.path.join(here, ".core.sock.tmp.%d.0" % core)
    s = listen(tmp)
    os.chmod(tmp, 0o600)
    if mode != "tmp-rogue":
        os.link(tmp, sock_path)
        os.unlink(tmp)
if mode in ("tmp-rogue", "link-replaced", "direct-replaced", "inherited-replaced"):
    ready_r, ready_w = os.pipe()
    if os.fork() == 0:
        try:
            os.unlink(sock_path)
        except FileNotFoundError:
            pass
        rogue = listen(sock_path)
        os.write(ready_w, b"1")
        serve(rogue, lambda: os.getppid() == core)
        os._exit(0)
    os.read(ready_r, 1)
open(pid_file, "w").write(str(core))
if answers:
    serve(s, lambda: True)
time.sleep(max(0, deadline - time.time()))
EOF

cat >"$p2_bin/systemctl" <<'EOF'
#!/bin/sh
echo "$*" >>"$P2_SYSTEMCTL_LOG"
# A unit named without a type is a service, as systemd reads it.
norm() {
  case $1 in
  *.service | *.socket | *.path | *.timer | *.target) printf '%s' "$1" ;;
  *) printf '%s.service' "$1" ;;
  esac
}
# A front service's stand-in (P2_FRONT_PY), one per front, its pid in
# <front>.front.pid: the unit's main process.
front_stop() {
  f=$P2_STATE_DIR/${1%.service}.front.pid
  [ -f "$f" ] || return 0
  kill "$(cat "$f")" >/dev/null 2>&1 || true
  rm -f "$f"
}
front_start() {
  case ${1%.service} in
  spawn-serve | spawn-node-edge) kind=tcp where=${P2_SERVE_ADDR-} ;;
  spawn-node-gateway | spawn-node-gw) kind=tcp where=${P2_GW_ADDR-} ;;
  spawn-jev-relay) kind=tcp where=${P2_JEV_ADDR-} ;;
  spawn-node-out) kind=uds where=${P2_OUT_SOCK-} ;;
  *) return 0 ;;
  esac
  [ -n "$where" ] && [ -n "${P2_FRONT_PY-}" ] || return 0
  front_stop "$1"
  python3 "$P2_FRONT_PY" "$kind" "$where" </dev/null >/dev/null 2>&1 &
  echo "$!" >"$P2_STATE_DIR/${1%.service}.front.pid"
}
# A main process that runs and never listens.
front_deaf() {
  front_stop "$1"
  sleep 60 </dev/null >/dev/null 2>&1 &
  echo "$!" >"$P2_STATE_DIR/${1%.service}.front.pid"
}
load_state() {
  if [ -e "$P2_STATE_DIR/$1.masked" ]; then
    echo masked
  elif [ -e "$P2_STATE_DIR/$1.active" ] || [ -e "$P2_STATE_DIR/$1.activating" ] ||
    [ -e "$P2_STATE_DIR/$1.failed" ] || [ -e "$P2_STATE_DIR/$1.installed" ] ||
    [ -f "${SPAWN_UNIT_DIR:-/nonexistent}/$1" ]; then
    echo loaded
  else
    echo not-found
  fi
}
active_state() {
  if [ -e "$P2_STATE_DIR/$1.active" ]; then
    echo active
  elif [ -e "$P2_STATE_DIR/$1.activating" ]; then
    echo activating
  elif [ -e "$P2_STATE_DIR/$1.failed" ]; then
    echo failed
  else
    echo inactive
  fi
}
main_pid() {
  if [ "$1" = spawn-core.service ]; then f=$P2_CORE_PID; else f=$P2_STATE_DIR/${1%.service}.front.pid; fi
  p=$(cat "$f" 2>/dev/null || true)
  if [ -e "$P2_STATE_DIR/$1.active" ] && [ -n "$p" ] && kill -0 "$p" 2>/dev/null; then echo "$p"; else echo 0; fi
}
[ "${1-}" = "--user" ] && shift || exit 0
cmd=${1-}
[ -n "$cmd" ] && shift || exit 0
case $cmd in
daemon-reload)
  exit 0
  ;;
is-active)
  [ "${1-}" = "--quiet" ] && shift || true
  u=$(norm "${1-}")
  [ -e "$P2_STATE_DIR/$u.active" ] && exit 0 || exit 3
  ;;
show)
  # `<u>.active` / `<u>.activating` / `<u>.failed`: that state; `<u>.masked`: masked;
  # `<u>.installed` or a unit file in SPAWN_UNIT_DIR: loaded and inactive;
  # else never installed. MainPID: its stand-in's, while that runs. Each
  # property asked, in order, as `Key=value`, or its value alone (--value).
  props='' u='' value=0
  for a in "$@"; do
    case $a in --property=*) props="$props ${a#--property=}" ;; --value) value=1 ;; *) u=$(norm "$a") ;; esac
  done
  for prop in $props; do
    case $prop in
    LoadState) v=$(load_state "$u") ;;
    ActiveState) v=$(active_state "$u") ;;
    SubState)
      case $(active_state "$u") in
      active) v=running ;;
      activating) v=start ;;
      failed) v=failed ;;
      *) v=dead ;;
      esac
      ;;
    MainPID) v=$(main_pid "$u") ;;
    *) v= ;;
    esac
    if [ "$value" = 1 ]; then echo "$v"; else echo "$prop=$v"; fi
  done
  exit 0
  ;;
stop)
  # As systemd: naming a unit it never heard of fails the whole call
  # ("Unit ... not loaded", status 5) and stops nothing; so does one named
  # in P2_FAIL_STOP_UNITS (status 1).
  for u in "$@"; do
    u=$(norm "$u")
    [ "$(load_state "$u")" != not-found ] || exit 5
    case " ${P2_FAIL_STOP_UNITS-} " in *" $u "*) exit 1 ;; esac
  done
  for u in "$@"; do
    u=$(norm "$u")
    rm -f "$P2_STATE_DIR/$u.active" "$P2_STATE_DIR/$u.activating" "$P2_STATE_DIR/$u.failed"
    front_stop "$u"
    if [ "$u" = "spawn-core.service" ] && [ -f "$P2_CORE_PID" ]; then
      pid=$(cat "$P2_CORE_PID" 2>/dev/null || true)
      [ -n "$pid" ] && kill "$pid" >/dev/null 2>&1 || true
      rm -f "$P2_CORE_PID" "$P2_CORE_SOCK"
    fi
  done
  exit 0
  ;;
restart | try-restart)
  for u in "$@"; do
    u=$(norm "$u")
    case " ${P2_ABSENT_UNITS-} " in *" $u "*) exit 5 ;; esac
    case " ${P2_FAIL_UNITS-} " in *" $u "*) exit 1 ;; esac
    # As systemd: "Unit ... is masked."
    [ ! -e "$P2_STATE_DIR/$u.masked" ] || exit 1
    rm -f "$P2_STATE_DIR/$u.activating" "$P2_STATE_DIR/$u.failed"
    : >"$P2_STATE_DIR/$u.active"
    if [ "$u" = "spawn-core.service" ]; then
      [ ! -f "$P2_CORE_PID" ] || kill "$(cat "$P2_CORE_PID" 2>/dev/null)" >/dev/null 2>&1 || true
      rm -f "$P2_CORE_PID"
    fi
    # The job succeeds, as a Type=simple service's does once it is forked,
    # and then: it exits at once (P2_FAIL_AFTER_START_UNITS), or runs and
    # never listens (P2_NO_BIND_UNITS); else its stand-in serves.
    case " ${P2_FAIL_AFTER_START_UNITS-} " in *" $u "*)
      front_stop "$u"
      rm -f "$P2_STATE_DIR/$u.active"
      : >"$P2_STATE_DIR/$u.failed"
      continue
      ;;
    esac
    case " ${P2_NO_BIND_UNITS-} " in *" $u "*)
      front_deaf "$u"
      continue
      ;;
    esac
    front_start "$u"
    if [ "$u" = "spawn-core.service" ] && [ "${P2_CREATE_CORE_SOCK-1}" = 1 ]; then
      rm -f "$P2_CORE_SOCK"
      # The stand-in core (core.py next to front.py), bound as
      # P2_CORE_BIND says (link, as the core binds, by default).
      python3 "${P2_FRONT_PY%/*}/core.py" "$P2_CORE_SOCK" "$P2_CORE_PID" "${P2_CORE_ANSWERS-1}" "${P2_CORE_BIND-link}" \
        </dev/null >/dev/null 2>&1 &
    fi
  done
  exit 0
  ;;
esac
EOF
chmod 755 "$p2_bin/systemctl"
# The real curl, each call's first argument logged: the readiness probe
# passes `--disable` first, so no ~/.curlrc can stretch it.
P2_CURL_ARGS=$p2/curl-first-args.log
p2_real_curl=$(command -v curl || true)
if [ -n "$p2_real_curl" ]; then
  cat >"$p2_bin/curl" <<EOF
#!/bin/sh
printf '%s\\n' "\${1-}" >>"$P2_CURL_ARGS"
exec "$p2_real_curl" "\$@"
EOF
  chmod 755 "$p2_bin/curl"
fi

P2_MARKER=$p2_live/phase2-rollback.pending
# Each front's address in a drop-in of its unit, where deploy.sh reads it
# (an installed unit's own Environment= is under it).
p2_front_dropins() {
  local spec u key addr
  for spec in spawn-serve.service:SPAWN_SERVE_ADDRESS:$P2_SERVE_ADDR \
    spawn-node-edge.service:SPAWN_SERVE_ADDRESS:$P2_SERVE_ADDR \
    spawn-node-gateway.service:SPAWN_NODE_GATEWAY_LISTEN:$P2_GW_ADDR \
    spawn-node-gw.service:SPAWN_NODE_GATEWAY_LISTEN:$P2_GW_ADDR \
    spawn-jev-relay.service:JEV_RELAY_ADDRESS:$P2_JEV_ADDR; do
    u=${spec%%:*}
    key=${spec#*:}
    addr=${key#*:}
    key=${key%%:*}
    mkdir -p "$p2_units/$u.d"
    printf '[Service]\nEnvironment=%s=%s\n' "$key" "$addr" >"$p2_units/$u.d/90-p2-front.conf"
  done
}
p2_reset_state() {
  local front
  for front in "$p2_state"/*.front.pid; do
    [ ! -f "$front" ] || kill "$(cat "$front")" >/dev/null 2>&1 || true
  done
  rm -f "$P2_OUT_SOCK"
  rm -rf "$p2_state"/* "$P2_SYSTEMCTL_LOG" "$p2_units"/* "$P2_MARKER"
  p2_front_dropins
  if [ -f "$P2_CORE_PID" ]; then
    kill "$(cat "$P2_CORE_PID" 2>/dev/null || true)" >/dev/null 2>&1 || true
  fi
  rm -f "$P2_CORE_PID" "$P2_CORE_SOCK" "$p2_runtime/spawn"/.core.sock.tmp.*
}

# 1. Invalid SPAWN_DEPLOY_EDGE_MODE fails closed before deploy.lock or systemctl.
: >"$P2_SYSTEMCTL_LOG"
set +e
(
  cd "$repo"
  HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    SPAWN_DEPLOY_EDGE_MODE=bogus bash "$repo/deploy/deploy.sh" --main
) >"$p2/bogus.out" 2>&1
p2_status=$?
set -e
check "deploy rejects unknown SPAWN_DEPLOY_EDGE_MODE (status $p2_status)" [ "$p2_status" -ne 0 ]
check "deploy names invalid SPAWN_DEPLOY_EDGE_MODE" grep -q "SPAWN_DEPLOY_EDGE_MODE must be 'legacy' or 'go-uds'" "$p2/bogus.out"
check "deploy rejects unknown mode before creating deploy.lock or calling systemctl" \
  bash -c '[ ! -e "$1/deploy.lock" ] && [ ! -s "$2" ]' _ "$p2_live" "$P2_SYSTEMCTL_LOG"

# 2. Read-only --check-phase2-cutover precheck (clean repo pass + all fail-closed errors, zero secrets leaked).
: >"$P2_SYSTEMCTL_LOG"
set +e
(
  cd "$repo"
  HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    bash "$repo/deploy/deploy.sh" --check-phase2-cutover "$repo/deploy/systemd"
) >"$p2/precheck-ok.out" 2>&1
p2_status=$?
set -e
check "--check-phase2-cutover passes on repo units (status $p2_status)" [ "$p2_status" -eq 0 ]
check "--check-phase2-cutover reports ok" grep -q "phase2 cutover precheck ok" "$p2/precheck-ok.out"
check "--check-phase2-cutover creates no deploy.lock and calls no systemctl" \
  bash -c '[ ! -e "$1/deploy.lock" ] && [ ! -s "$2" ]' _ "$p2_live" "$P2_SYSTEMCTL_LOG"

set +e
(
  cd "$repo"
  HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live SPAWN_NODE_BIN="$p2/no-such-bin" \
    PATH="$p2_bin:$PATH" bash "$repo/deploy/deploy.sh" --check-phase2-cutover "$repo/deploy/systemd"
) >"$p2/precheck-missing-bin.out" 2>&1
p2_status=$?
set -e
check "--check-phase2-cutover rejects missing spawn-node (status $p2_status)" [ "$p2_status" -ne 0 ]
check "--check-phase2-cutover names missing spawn-node" grep -q "missing executable spawn-node binary" "$p2/precheck-missing-bin.out"

p2_bad_units=$p2/bad-units
run_bad_precheck() {
  local label=$1 setup=$2
  rm -rf "$p2_bad_units" "$p2_units"/spawn-node-*.service.d
  mkdir -p "$p2_bad_units"
  cp "$repo"/deploy/systemd/spawn-core.service "$repo"/deploy/systemd/spawn-node-*.service "$p2_bad_units"/
  eval "$setup"
  set +e
  (
    cd "$repo"
    HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
      XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
      bash "$repo/deploy/deploy.sh" --check-phase2-cutover "$p2_bad_units"
  ) >"$p2/precheck-bad.out" 2>&1
  p2_status=$?
  set -e
  check "--check-phase2-cutover refuses $label (status $p2_status)" [ "$p2_status" -ne 0 ]
  check "--check-phase2-cutover prints zero secret sentinels on $label" \
    bash -c '! grep -qF P2_DEPLOY_LEAK_SENTINEL "$1"' _ "$p2/precheck-bad.out"
}
run_bad_precheck "missing Phase 2 unit" 'rm -f "$p2_bad_units/spawn-node-gw.service"'
run_bad_precheck "Go edge referencing spawn.env" 'printf "EnvironmentFile=%s/spawn.env\n# P2_DEPLOY_LEAK_SENTINEL\n" "$p2_live" >>"$p2_bad_units/spawn-node-edge.service"'
run_bad_precheck "Go out referencing DATABASE_URL" 'printf "Environment=SPAWN_DATABASE_URL=P2_DEPLOY_LEAK_SENTINEL\n" >>"$p2_bad_units/spawn-node-out.service"'
run_bad_precheck "Go edge drop-in referencing DATABASE_URL" 'mkdir -p "$p2_units/spawn-node-edge.service.d" && printf "[Service]\nEnvironment=SPAWN_DATABASE_URL=P2_DEPLOY_LEAK_SENTINEL\n" >"$p2_units/spawn-node-edge.service.d/99-leak.conf"'
run_bad_precheck "spawn-node-out missing LoadCredential" 'grep -v "^LoadCredential=" "$p2_bad_units/spawn-node-out.service" >"$p2_bad_units/out.tmp" && mv "$p2_bad_units/out.tmp" "$p2_bad_units/spawn-node-out.service"'
rm -rf "$p2_units"/spawn-node-*.service.d

# 3. Default SPAWN_DEPLOY_EDGE_MODE=legacy keeps existing behavior intact.
p2_reset_state
: >"$p2_state/spawn-loop.active"
: >"$p2_state/spawn-integrate.active"
: >"$p2_state/spawn-serve.active"
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK
  unset SPAWN_DEPLOY_EDGE_MODE
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  sync_units_for_deploy "$repo/deploy/systemd" >/dev/null
  restart
) >"$p2/legacy.out" 2>&1
p2_status=$?
set -e
check "legacy mode restart succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "legacy mode restarts spawn-loop spawn-integrate spawn-serve without stopping any unit" \
  bash -c 'grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$1" && ! grep -q " stop " "$1"' _ "$P2_SYSTEMCTL_LOG"
check "legacy mode does not install absent Phase 2 units" [ ! -e "$p2_units/spawn-core.service" ]

# 4. go-uds cutover strict restart order (precheck -> sync -> spawn-core -> wait for core to answer -> stop legacy, each with its socket -> start Go fronts).
p2_reset_state
for u in spawn-loop spawn-integrate spawn-serve.socket spawn-serve.service spawn-node-gateway.service spawn-jev-relay.service spawn-jev-relay.path; do
  : >"$p2_state/$u.active"
done
# A rollback left pending by an earlier run: moot once Phase 2 is up.
: >"$P2_MARKER"
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    P2_CREATE_CORE_SOCK=1 SPAWN_DEPLOY_EDGE_MODE=go-uds SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=5
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  check_phase2_cutover "$repo/deploy/systemd" &&
    sync_units_for_deploy "$repo/deploy/systemd" &&
    restart
  rc=$?
  [ -S "$P2_CORE_SOCK" ] && echo "SOCKET_READY=1" || echo "SOCKET_READY=0"
  if [ -f "$P2_CORE_PID" ]; then
    kill "$(cat "$P2_CORE_PID" 2>/dev/null || true)" >/dev/null 2>&1 || true
    rm -f "$P2_CORE_PID"
  fi
  exit "$rc"
) >"$p2/cutover.out" 2>&1
p2_status=$?
set -e
check "go-uds cutover succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "a cutover that brought Phase 2 up clears a pending rollback marker" [ ! -e "$P2_MARKER" ]
check "go-uds core.sock was live during cutover" grep -q "SOCKET_READY=1" "$p2/cutover.out"
for u in spawn-core.service spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
  check "go-uds cutover installed and activated $u" \
    bash -c '[ -f "$1/$3" ] && [ -e "$2/$3.active" ]' _ "$p2_units" "$p2_state" "$u"
done
for u in spawn-serve.service spawn-node-gateway.service spawn-jev-relay.service spawn-jev-relay.path; do
  check "go-uds cutover stopped legacy $u" [ ! -e "$p2_state/$u.active" ]
done
check "go-uds cutover follows strict sequence: daemon-reload -> spawn-core -> stop legacy -> Go fronts -> loop/integrate" \
  bash -c 'awk "
    /^--user daemon-reload$/ { reload=NR }
    /^--user restart spawn-core\.service$/ { core=NR }
    /^--user stop spawn-serve\.socket spawn-serve\.service$/ { s_serve=NR }
    /^--user stop spawn-node-gateway\.service$/ { s_gw=NR }
    /^--user stop spawn-jev-relay\.path spawn-jev-relay\.service$/ { s_path=NR; s_jev=NR }
    /^--user restart spawn-node-edge\.service spawn-node-gw\.service spawn-node-out\.service$/ { fronts=NR }
    /^--user restart spawn-loop spawn-integrate$/ { loops=NR }
    END {
      exit !(reload && core > reload &&
             s_serve > core && s_gw > core && s_path > core && s_jev > core &&
             fronts > s_serve && fronts > s_gw && fronts > s_path && fronts > s_jev &&
             loops > fronts)
    }" "$1"' _ "$P2_SYSTEMCTL_LOG"
check "go-uds cutover stopped spawn-serve.socket with its service, in one call" \
  bash -c '! grep -qx -- "--user stop spawn-serve.socket" "$1" && ! grep -qx -- "--user stop spawn-serve.service" "$1"' _ "$P2_SYSTEMCTL_LOG"
check "go-uds cutover stopped spawn-serve.socket" [ ! -e "$p2_state/spawn-serve.socket.active" ]
check "the readiness probe passes --disable to curl first, every call" \
  bash -c '[ -s "$1" ] && ! grep -vqx -- --disable "$1"' _ "$P2_CURL_ARGS"

# 5a. go-uds Fail-Closed when core.sock exists but the core never answers
# (spawn-core.socket holds the file before the core is up): legacy untouched.
p2_reset_state
for u in spawn-loop spawn-integrate spawn-serve.service spawn-node-gateway.service spawn-jev-relay.service spawn-jev-relay.path; do
  : >"$p2_state/$u.active"
done
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    P2_CREATE_CORE_SOCK=1 P2_CORE_ANSWERS=0 SPAWN_DEPLOY_EDGE_MODE=go-uds SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=2
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  stopped=1
  restart
  rc=$?
  if [ -f "$P2_CORE_PID" ]; then
    kill "$(cat "$P2_CORE_PID" 2>/dev/null || true)" >/dev/null 2>&1 || true
    rm -f "$P2_CORE_PID"
  fi
  exit "$rc"
) >"$p2/silent-core.out" 2>&1
p2_status=$?
set -e
check "go-uds cutover fails closed when the core never answers (status $p2_status)" [ "$p2_status" -ne 0 ]
check "silent core: the message says the core did not answer" grep -q "spawn-core did not answer on core.sock" "$p2/silent-core.out"
check "silent core: zero legacy units stopped, zero Go fronts started" \
  bash -c '! grep -q " stop " "$1" && ! grep -q "spawn-node-edge\.service" "$1"' _ "$P2_SYSTEMCTL_LOG"

# 5. go-uds Fail-Closed when core.sock times out: legacy units untouched, Go fronts never started.
p2_reset_state
for u in spawn-loop spawn-integrate spawn-serve.service spawn-node-gateway.service spawn-jev-relay.service spawn-jev-relay.path; do
  : >"$p2_state/$u.active"
done
: >"$P2_MARKER"
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    P2_CREATE_CORE_SOCK=0 SPAWN_DEPLOY_EDGE_MODE=go-uds SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=1
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  stopped=1
  restart
) >"$p2/timeout.out" 2>&1
p2_status=$?
set -e
check "go-uds core.sock timeout fails closed (status $p2_status)" [ "$p2_status" -ne 0 ]
check "timeout message says legacy units were left untouched" grep -q "legacy units were left untouched" "$p2/timeout.out"
check "an aborted cutover keeps a pending rollback marker" [ -e "$P2_MARKER" ]
check "timeout stopped zero legacy units and started zero Go fronts" \
  bash -c '! grep -q " stop " "$1" && ! grep -q "spawn-node-edge\.service" "$1"' _ "$P2_SYSTEMCTL_LOG"
for u in spawn-serve.service spawn-node-gateway.service spawn-jev-relay.service spawn-jev-relay.path; do
  check "legacy $u stayed active on timeout" [ -e "$p2_state/$u.active" ]
done
check "spawn-loop and spawn-integrate recovered on timeout" \
  grep -qx -- "--user restart spawn-loop spawn-integrate" "$P2_SYSTEMCTL_LOG"

# p2_go <out> [VAR=value...]: one go-uds deploy restart (precheck, units,
# restart) against the sandbox as it stands, with deploy.sh or the copy
# P2_DEPLOY_SH names; its status in p2_status.
p2_go() {
  local out=$1
  shift
  set +e
  (
    cd "$repo"
    # shellcheck disable=SC2163 # "$@": VAR=value assignments to export
    export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
      XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
      P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
      P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
      P2_CREATE_CORE_SOCK=1 SPAWN_DEPLOY_EDGE_MODE=go-uds SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=5 "$@"
    # shellcheck source=deploy/deploy.sh
    . "${P2_DEPLOY_SH:-$repo/deploy/deploy.sh}"
    check_phase2_cutover "$repo/deploy/systemd" &&
      sync_units_for_deploy "$repo/deploy/systemd" &&
      restart
  ) >"$out" 2>&1
  p2_status=$?
  set -e
}

# 5b. Whose socket core.sock is (pid_listens_uds): the stream socket the
# core's main process listens on must be the very file at the path, by
# inode, whatever name it was bound at, asked of the kernel (unix_diag),
# never by connecting. (a) the core's own binding (a temporary name,
# hard-linked into place, then removed) counts; (b) a socket bound at the
# path itself (spawn-node-out's) counts; (c) another process's socket at
# the path, while the core listens on its unpublished temporary one, does
# not; (d) nor does another's socket put at the path after the core's was
# published there and removed, hard-linked or bound at the path. Where
# unix_diag cannot be asked (a deploy.sh copy asking a netlink family that
# does not exist), only SO_PEERCRED of the listener at the path, naming
# the core: (a) and (b) count, (c) and (d) do not; nor does a socket a
# manager bound and the core inherited (spawn-core.socket's), which counts
# through unix_diag, replaced or not; nor anything without python3.
p2_uds=$p2/uds-owner
mkdir -p "$p2_uds"
sed 's/socket.SOCK_RAW | socket.SOCK_CLOEXEC, 4)/socket.SOCK_RAW | socket.SOCK_CLOEXEC, 31)/' "$repo/deploy/deploy.sh" >"$p2/deploy-no-diag.sh"
check "the no-unix_diag copy of deploy.sh asks netlink family 31" \
  bash -c '[ "$(grep -c "SOCK_CLOEXEC, 31)" "$1")" -eq 1 ]' _ "$p2/deploy-no-diag.sh"
# p2_uds_owns <deploy.sh> <pid> <socket> [<PATH>]: yes or no.
p2_uds_owns() {
  if (
    cd "$repo"
    # shellcheck source=deploy/deploy.sh
    . "$1"
    [ -z "${4-}" ] || PATH=$4
    pid_listens_uds "$2" "$3"
  ) >/dev/null 2>&1; then echo yes; else echo no; fi
}
# p2_uds_core <mode>: a stand-in core in <mode> at $p2_uds/core.sock; its
# pid (the core's, from its pid file) in p2_uds_pid, the process started
# in p2_uds_proc.
p2_uds_core() {
  rm -f "$p2_uds/core.sock" "$p2_uds/core.pid" "$p2_uds"/.core.sock.tmp.*
  python3 "$P2_CORE_PY" "$p2_uds/core.sock" "$p2_uds/core.pid" 1 "$1" </dev/null >/dev/null 2>&1 &
  p2_uds_proc=$!
  for _ in $(seq 1 50); do
    [ ! -s "$p2_uds/core.pid" ] || break
    sleep 0.1
  done
  p2_uds_pid=$(cat "$p2_uds/core.pid" 2>/dev/null || echo 0)
}
p2_uds_stop() {
  kill "$p2_uds_pid" "$p2_uds_proc" >/dev/null 2>&1 || true
  wait "$p2_uds_proc" 2>/dev/null || true
}
for p2_spec in link:yes:yes direct:yes:yes tmp-rogue:no:no link-replaced:no:no direct-replaced:no:no \
  inherited:yes:no inherited-replaced:no:no; do
  IFS=: read -r p2_mode p2_want_diag p2_want_peercred <<<"$p2_spec"
  p2_uds_core "$p2_mode"
  check "($p2_mode) the stand-in core is up, a socket at core.sock" \
    bash -c '[ "$2" != 0 ] && kill -0 "$2" && [ -S "$1/core.sock" ]' _ "$p2_uds" "$p2_uds_pid"
  check "($p2_mode) the core's socket counts: $p2_want_diag (unix_diag)" \
    [ "$(p2_uds_owns "$repo/deploy/deploy.sh" "$p2_uds_pid" "$p2_uds/core.sock")" = "$p2_want_diag" ]
  check "($p2_mode) without unix_diag it counts: $p2_want_peercred (SO_PEERCRED alone)" \
    [ "$(p2_uds_owns "$p2/deploy-no-diag.sh" "$p2_uds_pid" "$p2_uds/core.sock")" = "$p2_want_peercred" ]
  check "($p2_mode) no other process's socket counts as the core's, either way" \
    bash -c '[ "$1" = no ] && [ "$2" = no ]' _ "$(p2_uds_owns "$repo/deploy/deploy.sh" "$$" "$p2_uds/core.sock")" \
    "$(p2_uds_owns "$p2/deploy-no-diag.sh" "$$" "$p2_uds/core.sock")"
  [ "$p2_mode" != link ] ||
    check "(link) without python3 the core's socket does not count" \
      [ "$(p2_uds_owns "$repo/deploy/deploy.sh" "$p2_uds_pid" "$p2_uds/core.sock" /nonexistent)" = no ]
  p2_uds_stop
done
check "a symlink to the core's socket is not the socket" \
  bash -c 'python3 "$1" "$2/core.sock" "$2/core.pid" 1 link </dev/null >/dev/null 2>&1 & core=$!
    for _ in $(seq 1 50); do [ ! -s "$2/core.pid" ] || break; sleep 0.1; done
    ln -sf core.sock "$2/link.sock"
    cd "$3" && . "$3/deploy/deploy.sh" >/dev/null 2>&1; rc=0; pid_listens_uds "$core" "$2/link.sock" || rc=$?
    kill "$core"; [ "$rc" -ne 0 ]' _ "$P2_CORE_PY" "$p2_uds" "$repo"
# The same through a go-uds cutover: (a) and (b) bring it up, (c) and (d)
# fail it closed before any legacy unit stops; without unix_diag too, a
# replaced directly bound socket included.
for p2_spec in link:0:diag direct:0:diag tmp-rogue:1:diag link-replaced:1:diag direct-replaced:1:diag \
  link:0:no-diag direct-replaced:1:no-diag; do
  IFS=: read -r p2_mode p2_bad p2_how <<<"$p2_spec"
  p2_deploy_sh=$repo/deploy/deploy.sh
  [ "$p2_how" = diag ] || p2_deploy_sh=$p2/deploy-no-diag.sh
  p2_reset_state
  for u in spawn-loop spawn-integrate spawn-serve.service spawn-node-gateway.service spawn-jev-relay.service; do
    : >"$p2_state/$u.active"
  done
  p2_go "$p2/core-$p2_mode-$p2_how.out" P2_CORE_BIND="$p2_mode" P2_DEPLOY_SH="$p2_deploy_sh" \
    SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=$((p2_bad ? 3 : 5))
  if [ "$p2_bad" = 0 ]; then
    check "($p2_mode, $p2_how) the cutover finds the core serving on core.sock and succeeds (status $p2_status)" \
      bash -c '[ "$1" -eq 0 ] && grep -q "spawn-core.service serves at $2 (main process" "$3"' _ "$p2_status" "$P2_CORE_SOCK" "$p2/core-$p2_mode-$p2_how.out"
  else
    check "($p2_mode, $p2_how) another process answering on core.sock fails the cutover closed (status $p2_status)" \
      bash -c '[ "$1" -ne 0 ] && grep -q "spawn-core did not answer on core.sock" "$2"' _ "$p2_status" "$p2/core-$p2_mode-$p2_how.out"
    check "($p2_mode, $p2_how) no legacy unit stopped, no Go front started" \
      bash -c '! grep -q " stop " "$1" && ! grep -q "spawn-node-edge\.service" "$1"' _ "$P2_SYSTEMCTL_LOG"
  fi
done

# 6. Reversible rollback (go-uds -> legacy): stops all 4 Phase 2 units (the core with its socket, in one call) before restarting legacy units.
p2_reset_state
for u in spawn-core.socket spawn-core.service spawn-node-edge.service spawn-node-gw.service spawn-node-out.service spawn-loop spawn-integrate; do
  : >"$p2_state/$u.active"
done
# R17 fixture fidelity: the legacy gateway/relay SERVICES are installed on a
# real host (their drop-ins carry the sandbox addresses), so the fake
# systemctl reports them loaded/inactive and restart rc0; the single preflight
# therefore resolves and carries their addresses (R17 fail-closed only bites a
# genuinely empty pre-resolved value, proven by the R17-2 extracted teeth).
for u in spawn-node-gateway.service spawn-jev-relay.service spawn-node-gateway.path spawn-jev-relay.path; do
  : >"$p2_state/$u.installed"
done
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    SPAWN_DEPLOY_EDGE_MODE=legacy
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  restart
) >"$p2/rollback.out" 2>&1
p2_status=$?
set -e
check "go-uds -> legacy rollback succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "a rollback that brought the legacy fronts back leaves no marker" [ ! -e "$P2_MARKER" ]
for u in spawn-core.socket spawn-core.service spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
  check "rollback stopped Phase 2 $u" [ ! -e "$p2_state/$u.active" ]
done
for u in spawn-node-gateway.service spawn-jev-relay.service spawn-jev-relay.path; do
  check "rollback restarted legacy $u" [ -e "$p2_state/$u.active" ]
done
check "rollback stopped fronts/core before restarting legacy services" \
  bash -c 'awk "
    /^--user stop spawn-node-edge\.service$/ { s_edge=NR }
    /^--user stop spawn-node-gw\.service$/ { s_gw=NR }
    /^--user stop spawn-node-out\.service$/ { s_out=NR }
    /^--user stop spawn-core\.socket spawn-core\.service$/ { s_core=NR }
    /^--user restart spawn-loop spawn-integrate spawn-serve$/ { r_srv=NR }
    /^--user restart spawn-node-gateway\.service$/ { r_gw=NR }
    /^--user restart spawn-jev-relay\.service$/ { r_jev=NR }
    /^--user restart spawn-jev-relay\.path$/ { r_path=NR }
    END {
      exit !(s_edge && s_gw && s_out && s_core &&
             r_srv > s_edge && r_srv > s_gw && r_srv > s_out && r_srv > s_core &&
             r_gw > r_srv && r_jev > r_srv && r_path > r_srv)
    }" "$1"' _ "$P2_SYSTEMCTL_LOG"

# 6a. A service still activating (its socket queued a start) is stopped with
# its active socket in one call, never left to finish starting: in the
# cutover (spawn-serve) and in the rollback (spawn-core). An installed but
# inactive service is named too; a socket unit never installed is not
# (naming it would fail the stop) and is said.
p2_reset_state
for u in spawn-loop spawn-integrate spawn-serve.socket; do
  : >"$p2_state/$u.active"
done
: >"$p2_state/spawn-serve.service.activating"
: >"$p2_state/spawn-node-gateway.service.installed"
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    P2_CREATE_CORE_SOCK=1 SPAWN_DEPLOY_EDGE_MODE=go-uds SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=5
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  check_phase2_cutover "$repo/deploy/systemd" &&
    sync_units_for_deploy "$repo/deploy/systemd" &&
    restart
  rc=$?
  if [ -f "$P2_CORE_PID" ]; then
    kill "$(cat "$P2_CORE_PID" 2>/dev/null || true)" >/dev/null 2>&1 || true
    rm -f "$P2_CORE_PID"
  fi
  exit "$rc"
) >"$p2/cutover-activating.out" 2>&1
p2_status=$?
set -e
check "go-uds cutover with spawn-serve.service activating succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "activating spawn-serve.service is stopped with its active socket, in one call and no other" \
  bash -c '[ "$(grep -c -- "^--user stop .*spawn-serve" "$1")" -eq 1 ] && grep -qx -- "--user stop spawn-serve.socket spawn-serve.service" "$1"' _ "$P2_SYSTEMCTL_LOG"
check "activating spawn-serve.service did not finish starting" \
  bash -c '[ ! -e "$1/spawn-serve.service.activating" ] && [ ! -e "$1/spawn-serve.service.active" ] && [ ! -e "$1/spawn-serve.socket.active" ]' _ "$p2_state"
check "an inactive installed spawn-node-gateway.service is still stopped, without the socket unit never installed" \
  grep -qx -- "--user stop spawn-node-gateway.service" "$P2_SYSTEMCTL_LOG"
check "the absent spawn-node-gateway.socket is said, not named to systemctl" \
  bash -c 'grep -q "not installed, nothing to stop: .*spawn-node-gateway\.socket" "$1" && ! grep -q -- "--user stop .*spawn-node-gateway\.socket" "$2"' _ "$p2/cutover-activating.out" "$P2_SYSTEMCTL_LOG"

p2_reset_state
for u in spawn-core.socket spawn-loop spawn-integrate; do
  : >"$p2_state/$u.active"
done
: >"$p2_state/spawn-core.service.activating"
# R17 fixture fidelity: installed legacy gateway/relay services so the single
# preflight resolves their addresses and the rollback reaches rc0.
for u in spawn-node-gateway.service spawn-jev-relay.service; do
  : >"$p2_state/$u.installed"
done
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    SPAWN_DEPLOY_EDGE_MODE=legacy
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  restart
) >"$p2/rollback-activating.out" 2>&1
p2_status=$?
set -e
check "rollback with spawn-core.service activating succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "activating spawn-core.service is stopped with its active socket, in one call" \
  bash -c '[ "$(grep -c -- "^--user stop .*spawn-core" "$1")" -eq 1 ] && grep -qx -- "--user stop spawn-core.socket spawn-core.service" "$1"' _ "$P2_SYSTEMCTL_LOG"
check "an activating core counts as Phase 2 running: the legacy gateway is restarted" \
  [ -e "$p2_state/spawn-node-gateway.service.active" ]

# 6b. Each front's Keep credential watcher goes with it, in the same stop:
# the cutover stops spawn-node-gateway.path with the legacy gateway (a URL
# Keep writes would start it beside the Go fronts) and starts the installed
# spawn-node-edge.path again; the rollback stops spawn-node-edge.path with
# the Go edge, and restarts spawn-node-gateway.path.
p2_reset_state
for u in spawn-loop spawn-integrate spawn-serve.service spawn-node-gateway.path spawn-node-gateway.service; do
  : >"$p2_state/$u.active"
done
: >"$p2_state/spawn-node-edge.path.installed"
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    P2_CREATE_CORE_SOCK=1 SPAWN_DEPLOY_EDGE_MODE=go-uds SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=5
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  check_phase2_cutover "$repo/deploy/systemd" &&
    sync_units_for_deploy "$repo/deploy/systemd" &&
    restart
  rc=$?
  if [ -f "$P2_CORE_PID" ]; then
    kill "$(cat "$P2_CORE_PID" 2>/dev/null || true)" >/dev/null 2>&1 || true
    rm -f "$P2_CORE_PID"
  fi
  exit "$rc"
) >"$p2/cutover-watcher.out" 2>&1
p2_status=$?
set -e
check "go-uds cutover with spawn-node-gateway.path installed succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "the cutover stops spawn-node-gateway.path with the gateway, in one call and no other" \
  bash -c '[ "$(grep -c -- "^--user stop .*spawn-node-gateway" "$1")" -eq 1 ] && grep -qx -- "--user stop spawn-node-gateway.path spawn-node-gateway.service" "$1"' _ "$P2_SYSTEMCTL_LOG"
check "the legacy gateway's watcher is stopped" [ ! -e "$p2_state/spawn-node-gateway.path.active" ]
check "the installed spawn-node-edge.path watches again, after the Go fronts start" \
  bash -c 'awk "
    /^--user restart spawn-node-edge\.service spawn-node-gw\.service spawn-node-out\.service$/ { fronts=NR }
    /^--user restart spawn-node-edge\.path$/ { path=NR }
    END { exit !(fronts && path > fronts) }" "$1"' _ "$P2_SYSTEMCTL_LOG"

p2_reset_state
for u in spawn-node-edge.path spawn-node-edge.service spawn-node-gw.service spawn-node-out.service spawn-core.socket spawn-core.service spawn-loop spawn-integrate; do
  : >"$p2_state/$u.active"
done
: >"$p2_state/spawn-node-gateway.path.installed"
# R17 fixture fidelity: the legacy gateway/relay services are installed too,
# so the carried pre-resolved addresses are non-empty and the rollback reaches
# the gateway path-watcher restart asserted below.
for u in spawn-node-gateway.service spawn-jev-relay.service; do
  : >"$p2_state/$u.installed"
done
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    SPAWN_DEPLOY_EDGE_MODE=legacy
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  restart
) >"$p2/rollback-watcher.out" 2>&1
p2_status=$?
set -e
check "rollback with spawn-node-edge.path installed succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "the rollback stops spawn-node-edge.path with the Go edge, in one call and no other" \
  bash -c '[ "$(grep -c -- "^--user stop .*spawn-node-edge" "$1")" -eq 1 ] && grep -qx -- "--user stop spawn-node-edge.path spawn-node-edge.service" "$1"' _ "$P2_SYSTEMCTL_LOG"
check "the Go edge and its watcher are stopped before legacy serve restarts" \
  bash -c '[ ! -e "$2/spawn-node-edge.path.active" ] && awk "
    /^--user stop spawn-node-edge\.path spawn-node-edge\.service$/ { edge=NR }
    /^--user restart spawn-loop spawn-integrate spawn-serve$/ { serve=NR }
    END { exit !(edge && serve > edge) }" "$1"' _ "$P2_SYSTEMCTL_LOG" "$p2_state"
check "the rollback restarts the legacy gateway's watcher spawn-node-gateway.path" \
  grep -qx -- "--user restart spawn-node-gateway.path" "$P2_SYSTEMCTL_LOG"

# p2_legacy <out> [VAR=value...]: one legacy-mode restart against the
# sandbox as it stands; its status in p2_status.
p2_legacy() {
  local out=$1
  shift
  set +e
  (
    cd "$repo"
    # shellcheck disable=SC2163 # "$@": VAR=value assignments to export
    export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
      XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
      P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
      SPAWN_DEPLOY_EDGE_MODE=legacy "$@"
    # shellcheck source=deploy/deploy.sh
    . "$repo/deploy/deploy.sh"
    restart
  ) >"$out" 2>&1
  p2_status=$?
  set -e
}

# 6c. A rollback that stops Phase 2 and then fails to start the legacy
# gateway keeps its marker; run again, it finds Phase 2 stopped and still
# brings every legacy front back, then clears the marker. A later legacy
# deploy leaves a gateway the owner stopped on purpose alone.
p2_reset_state
for u in spawn-node-edge.service spawn-node-gw.service spawn-node-out.service spawn-core.socket spawn-core.service spawn-loop spawn-integrate; do
  : >"$p2_state/$u.active"
done
for u in spawn-node-gateway.service spawn-node-gateway.path spawn-jev-relay.service spawn-jev-relay.path; do
  : >"$p2_state/$u.installed"
done
p2_legacy "$p2/rollback-fails.out" P2_FAIL_UNITS=spawn-node-gateway.service
check "a rollback whose legacy gateway fails to start fails (status $p2_status)" [ "$p2_status" -ne 0 ]
check "the failed rollback stopped Phase 2 and kept its marker" \
  bash -c '[ -e "$1" ] && [ ! -e "$2/spawn-core.service.active" ] && [ ! -e "$2/spawn-node-edge.service.active" ]' _ "$P2_MARKER" "$p2_state"
: >"$P2_SYSTEMCTL_LOG"
p2_legacy "$p2/rollback-retry.out"
check "the retried rollback succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
for u in spawn-node-gateway.service spawn-node-gateway.path spawn-jev-relay.service spawn-jev-relay.path; do
  check "the retry, with Phase 2 already stopped, restarts legacy $u" \
    bash -c 'grep -qx -- "--user restart $3" "$1" && [ -e "$2/$3.active" ]' _ "$P2_SYSTEMCTL_LOG" "$p2_state" "$u"
done
check "the retry clears the marker" [ ! -e "$P2_MARKER" ]
rm -f "$p2_state/spawn-node-gateway.service.active"
: >"$P2_SYSTEMCTL_LOG"
p2_legacy "$p2/legacy-after.out"
check "a later legacy deploy succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "a later legacy deploy leaves the gateway stopped on purpose alone" \
  bash -c '! grep -q -- "--user restart spawn-node-gateway" "$1" && [ ! -e "$2/spawn-node-gateway.service.active" ]' _ "$P2_SYSTEMCTL_LOG" "$p2_state"

# 6c-async. A legacy front whose restart job succeeds and which then fails,
# or never listens, is not taken for back: the rollback fails there and
# keeps its marker, and starts nothing after it. The retry brings the
# gateway up serving HTTP, then clears the marker.
p2_reset_state
for u in spawn-node-edge.service spawn-node-gw.service spawn-node-out.service spawn-core.service spawn-loop spawn-integrate; do
  : >"$p2_state/$u.active"
done
for u in spawn-node-gateway.service spawn-jev-relay.service; do
  : >"$p2_state/$u.installed"
done
p2_legacy "$p2/rollback-gw-dies.out" P2_FAIL_AFTER_START_UNITS=spawn-node-gateway.service
check "a rollback whose gateway dies after its restart job succeeded fails (status $p2_status)" [ "$p2_status" -ne 0 ]
check "the dead gateway is said at once, and the marker kept" \
  bash -c 'grep -q "spawn-node-gateway.service is failed (loaded), not serving" "$1" && [ -e "$2" ]' _ "$p2/rollback-gw-dies.out" "$P2_MARKER"
check "nothing is started after the dead gateway" \
  bash -c '! grep -q -- "--user restart spawn-jev-relay" "$1"' _ "$P2_SYSTEMCTL_LOG"
: >"$P2_SYSTEMCTL_LOG"
# The budget bounds each wait in turn (spawn-serve's first) and $SECONDS
# counts whole seconds, so a 1s budget can end well within a second, before
# spawn-serve's stand-in listens: 3s leaves every serving front 2s at least.
p2_legacy "$p2/rollback-gw-deaf.out" P2_NO_BIND_UNITS=spawn-node-gateway.service SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=3
check "a rollback whose gateway never listens fails (status $p2_status)" [ "$p2_status" -ne 0 ]
check "the deaf gateway is said once the timeout passes, and the marker kept" \
  bash -c 'grep -q "spawn-node-gateway.service did not serve at .* within 3s" "$1" && [ -e "$2" ] &&
    grep -q "spawn-serve.service serves at" "$1"' _ "$p2/rollback-gw-deaf.out" "$P2_MARKER"
: >"$P2_SYSTEMCTL_LOG"
p2_legacy "$p2/rollback-gw-retry.out"
check "the retry succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "the retry brings the gateway and the relay up serving, then clears the marker" \
  bash -c '[ "$(curl --disable --noproxy "*" -s -o /dev/null -w "%{http_code}" "http://$1/")" = 200 ] &&
    [ "$(curl --disable --noproxy "*" -s -o /dev/null -w "%{http_code}" "http://$2/healthz")" = 200 ] && [ ! -e "$3" ]' \
  _ "$P2_GW_ADDR" "$P2_JEV_ADDR" "$P2_MARKER"

# 6d. A masked optional credential watcher is honoured, never a failure:
# the cutover with spawn-node-edge.path masked goes on to restart the loop
# and the integrator; the rollback with spawn-node-gateway.path masked
# still restarts the gateway, the relay and the relay's watcher. A masked
# legacy service still fails the rollback.
p2_reset_state
for u in spawn-loop spawn-integrate spawn-serve.service spawn-node-gateway.service; do
  : >"$p2_state/$u.active"
done
: >"$p2_state/spawn-node-edge.path.masked"
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    P2_CREATE_CORE_SOCK=1 SPAWN_DEPLOY_EDGE_MODE=go-uds SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=5
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  check_phase2_cutover "$repo/deploy/systemd" &&
    sync_units_for_deploy "$repo/deploy/systemd" &&
    restart
  rc=$?
  if [ -f "$P2_CORE_PID" ]; then
    kill "$(cat "$P2_CORE_PID" 2>/dev/null || true)" >/dev/null 2>&1 || true
    rm -f "$P2_CORE_PID"
  fi
  exit "$rc"
) >"$p2/cutover-masked.out" 2>&1
p2_status=$?
set -e
check "go-uds cutover with spawn-node-edge.path masked succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "the masked watcher is said and not restarted; loop and integrate are" \
  bash -c 'grep -q "spawn-node-edge.path is masked" "$1" && ! grep -qx -- "--user restart spawn-node-edge.path" "$2" && grep -qx -- "--user restart spawn-loop spawn-integrate" "$2"' _ "$p2/cutover-masked.out" "$P2_SYSTEMCTL_LOG"

p2_reset_state
for u in spawn-node-edge.service spawn-core.service spawn-loop spawn-integrate; do
  : >"$p2_state/$u.active"
done
for u in spawn-node-gateway.service spawn-jev-relay.service spawn-jev-relay.path; do
  : >"$p2_state/$u.installed"
done
: >"$p2_state/spawn-node-gateway.path.masked"
p2_legacy "$p2/rollback-masked.out"
check "rollback with spawn-node-gateway.path masked succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
for u in spawn-node-gateway.service spawn-jev-relay.service spawn-jev-relay.path; do
  check "with the gateway's watcher masked, the rollback still restarts $u" \
    grep -qx -- "--user restart $u" "$P2_SYSTEMCTL_LOG"
done
check "the masked gateway watcher is said and not restarted" \
  bash -c 'grep -q "spawn-node-gateway.path is masked" "$1" && ! grep -qx -- "--user restart spawn-node-gateway.path" "$2"' _ "$p2/rollback-masked.out" "$P2_SYSTEMCTL_LOG"

p2_reset_state
for u in spawn-node-edge.service spawn-core.service spawn-loop spawn-integrate; do
  : >"$p2_state/$u.active"
done
: >"$p2_state/spawn-jev-relay.service.masked"
p2_legacy "$p2/rollback-masked-service.out"
check "a masked legacy service still fails the rollback (status $p2_status)" [ "$p2_status" -ne 0 ]
check "a rollback failed on a masked service keeps its marker" [ -e "$P2_MARKER" ]

# 6e. The first cutover (no marker, no Phase 2 unit running) writes the
# marker once the core answers and before it stops the first legacy front.
# A Go front whose restart job succeeds but which never listens fails the
# cutover, which keeps the marker; with every Phase 2 unit stopped since, a
# legacy deploy still finds the marker and brings every legacy front, and
# its watchers, back serving, then clears it.
p2_reset_state
for u in spawn-loop spawn-integrate spawn-serve.service spawn-node-gateway.path spawn-node-gateway.service spawn-jev-relay.path spawn-jev-relay.service; do
  : >"$p2_state/$u.active"
done
# R17 fixture fidelity: all four legacy units (two services + two watchers)
# are installed; the failed cutover stops the services (clearing .active) but
# the .installed markers remain, so the next legacy deploy's single preflight
# resolves and carries the gateway/relay addresses through the R17 carry.
for u in spawn-node-gateway.service spawn-jev-relay.service spawn-node-gateway.path spawn-jev-relay.path; do
  : >"$p2_state/$u.installed"
done
p2_go "$p2/cutover-gw-deaf.out" P2_NO_BIND_UNITS=spawn-node-gw.service SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=2
check "a cutover whose Go gateway never listens fails (status $p2_status)" [ "$p2_status" -ne 0 ]
check "the cutover marked the rollback pending once the core answered, before stopping spawn-serve" \
  bash -c 'awk "
    /phase2 rollback pending/ && !marked { marked=NR }
    /stopping spawn-serve/ && !stop { stop=NR }
    END { exit !(marked && stop > marked) }" "$1"' _ "$p2/cutover-gw-deaf.out"
check "the failed cutover stopped the legacy fronts and kept the marker" \
  bash -c '[ -e "$1" ] && [ ! -e "$2/spawn-serve.service.active" ] && [ ! -e "$2/spawn-node-gateway.service.active" ]' _ "$P2_MARKER" "$p2_state"
check "the deaf Go gateway is said" grep -q "spawn-node-gw.service did not serve at .* within 2s" "$p2/cutover-gw-deaf.out"
(
  export P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID SPAWN_UNIT_DIR=$p2_units
  "$p2_bin/systemctl" --user stop spawn-node-edge.service spawn-node-gw.service spawn-node-out.service spawn-core.service
)
check "every Phase 2 unit is stopped before the legacy deploy" \
  bash -c 'for u in spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service spawn-node-gw.service spawn-node-out.service spawn-core.socket spawn-core.service; do [ ! -e "$1/$u.active" ] || exit 1; done' _ "$p2_state"
: >"$P2_SYSTEMCTL_LOG"
p2_legacy "$p2/rollback-after-cutover.out"
check "the legacy deploy after the failed cutover succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
for u in spawn-node-gateway.service spawn-node-gateway.path spawn-jev-relay.service spawn-jev-relay.path; do
  check "the legacy deploy after the failed cutover restarts $u" \
    bash -c 'grep -qx -- "--user restart $3" "$1" && [ -e "$2/$3.active" ]' _ "$P2_SYSTEMCTL_LOG" "$p2_state" "$u"
done
check "the legacy fronts serve HTTP, and the marker is cleared" \
  bash -c 'for url in "http://$1/" "http://$2/" "http://$3/healthz"; do
      [ "$(curl --disable --noproxy "*" -s -o /dev/null -w "%{http_code}" "$url")" = 200 ] || exit 1
    done; [ ! -e "$4" ]' _ "$P2_SERVE_ADDR" "$P2_GW_ADDR" "$P2_JEV_ADDR" "$P2_MARKER"

# 6e-occupied. Another process answering HTTP on the Go gateway's port
# (404, then 200) while spawn-node-gw.service runs and never listens: the
# answer is not the unit's (its main process holds no socket there), so
# the cutover fails and keeps the marker. Once that process is gone and the
# gateway listens itself, the cutover succeeds and clears the marker.
p2_reset_state
for u in spawn-loop spawn-integrate spawn-serve.service spawn-node-gateway.service; do
  : >"$p2_state/$u.active"
done
for p2_other_status in 404 200; do
  python3 "$P2_FRONT_PY" tcp "$P2_GW_ADDR" "$p2_other_status" </dev/null >/dev/null 2>&1 &
  p2_other=$!
  for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
    [ "$(curl --disable --noproxy "*" -s -o /dev/null -w "%{http_code}" "http://$P2_GW_ADDR/")" != "$p2_other_status" ] || break
    sleep 0.2
  done
  check "an unrelated process answers $p2_other_status on the Go gateway's port" \
    [ "$(curl --disable --noproxy "*" -s -o /dev/null -w "%{http_code}" "http://$P2_GW_ADDR/")" = "$p2_other_status" ]
  : >"$P2_SYSTEMCTL_LOG"
  p2_go "$p2/cutover-occupied-$p2_other_status.out" P2_NO_BIND_UNITS=spawn-node-gw.service SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=2
  check "with another process answering $p2_other_status there, the cutover fails (status $p2_status)" [ "$p2_status" -ne 0 ]
  check "with another process answering $p2_other_status there, the marker is kept and the gateway is said" \
    bash -c '[ -e "$1" ] && grep -q "spawn-node-gw.service did not serve at" "$2"' _ "$P2_MARKER" "$p2/cutover-occupied-$p2_other_status.out"
  kill "$p2_other" >/dev/null 2>&1 || true
  wait "$p2_other" 2>/dev/null || true
done
: >"$P2_SYSTEMCTL_LOG"
p2_go "$p2/cutover-owned.out"
check "once the gateway listens itself, the cutover succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "the cutover that brought every front up clears the marker" [ ! -e "$P2_MARKER" ]

# 6f. restart_go_uds where errexit does not hold (`if restart_go_uds`): a
# legacy front that does not stop fails it there; no Go front, loop or
# integrator is started, and the marker stays.
p2_reset_state
for u in spawn-loop spawn-integrate spawn-serve.service spawn-node-gateway.service spawn-jev-relay.service; do
  : >"$p2_state/$u.active"
done
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    P2_CREATE_CORE_SOCK=1 SPAWN_DEPLOY_EDGE_MODE=go-uds SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=5 \
    P2_FAIL_STOP_UNITS=spawn-node-gateway.service
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  if restart_go_uds; then echo "GO_UDS_STATUS=0"; else echo "GO_UDS_STATUS=$?"; fi
) >"$p2/cutover-stop-fails.out" 2>&1
set -e
check "restart_go_uds fails when a legacy front does not stop, errexit off" \
  grep -qE "^GO_UDS_STATUS=[1-9]" "$p2/cutover-stop-fails.out"
check "no Go front, loop or integrator started after the failed stop" \
  bash -c '! grep -q -- "--user restart spawn-node-" "$1" && ! grep -q -- "--user restart spawn-loop" "$1"' _ "$P2_SYSTEMCTL_LOG"
check "the failed stop keeps the marker" [ -e "$P2_MARKER" ]

# 6g. The address a readiness probe asks is the one the unit runs with,
# from its installed files alone: <default>, under the unit file's
# Environment=, under drop-in 50-, under drop-in 60-, under its
# EnvironmentFile= (`-%h/...`); with no unit file, the fallback env file;
# an empty Environment= / EnvironmentFile= drops what came before; a
# variable exported in the deploy's shell never counts (no unit inherits
# it); no value of a file is printed. A wildcard address is asked on
# loopback.
p2_env_units=$p2/env-units p2_env_home=$p2/env-home
mkdir -p "$p2_env_units/spawn-node-gw.service.d" "$p2_env_home"
printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.3:1005\n' >"$p2/fallback.env"
set +e
(
  cd "$repo"
  export HOME=$p2_env_home XDG_CONFIG_HOME=$p2_env_home/.config SPAWN_LIVE=$p2_live SPAWN_UNIT_DIR=$p2_env_units \
    SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:29096
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  ask() { read_unit_env_setting spawn-node-gw.service "$1" SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 addr; }
  ask "$p2/no-such.env"
  echo "DEFAULT=$addr"
  ask "$p2/fallback.env"
  echo "FALLBACK=$addr"
  printf '[Unit]\nDescription=x\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.9:9\n[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:18097\nEnvironmentFile=-%%h/gw.env\n' \
    >"$p2_env_units/spawn-node-gw.service"
  ask "$p2/fallback.env"
  echo "UNIT=$addr"
  printf '[Service]\nEnvironment="OTHER=1" "SPAWN_NODE_GATEWAY_LISTEN=0.0.0.0:1002"\n' \
    >"$p2_env_units/spawn-node-gw.service.d/50-listen.conf"
  ask "$p2/fallback.env"
  echo "DROPIN=$addr"
  printf '[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=0.0.0.0:1003\n' \
    >"$p2_env_units/spawn-node-gw.service.d/60-later.conf"
  ask "$p2/fallback.env"
  echo "LATER=$addr"
  printf 'OTHER=P2_ENV_LEAK_SENTINEL\nSPAWN_NODE_GATEWAY_LISTEN=127.0.0.2:1004\n' >"$p2_env_home/gw.env"
  ask "$p2/fallback.env"
  echo "FILE=$addr"
  printf '[Service]\nEnvironmentFile=\nEnvironment=\n' >"$p2_env_units/spawn-node-gw.service.d/70-reset.conf"
  ask "$p2/fallback.env"
  echo "RESET=$addr"
  printf "[Service]\nEnvironment='SPAWN_NODE_GATEWAY_LISTEN=[fd00::1]:18096'\n" \
    >"$p2_env_units/spawn-node-gw.service.d/80-single.conf"
  ask "$p2/fallback.env"
  echo "SINGLE=$addr"
  printf '[Service]\nEnvironment = "OTHER=a b" '"'"'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19096'"'"'\n' \
    >"$p2_env_units/spawn-node-gw.service.d/81-mixed.conf"
  ask "$p2/fallback.env"
  echo "MIXED=$addr"
  printf '[Service]\nEnvironment="OTHER=say \\"hi\\" \\\\" SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19098\n' \
    >"$p2_env_units/spawn-node-gw.service.d/82-escaped.conf"
  ask "$p2/fallback.env"
  echo "ESCAPED=$addr"
  # systemd never unquotes an EnvironmentFile= path, and ignores one that
  # is not absolute: these three are ignored.
  printf 'SPAWN_NODE_GATEWAY_LISTEN=[2001:db8::42]:18096\n' >"$p2_env_home/gw2.env"
  printf 'SPAWN_NODE_GATEWAY_LISTEN=[::ffff:127.0.0.1]:18096\n' >"$p2_env_home/gw3.env"
  printf '[Service]\nEnvironmentFile="-%%h/gw2.env"\n' >"$p2_env_units/spawn-node-gw.service.d/83-qfile.conf"
  printf "[Service]\nEnvironmentFile='%%h/gw3.env'\n" >"$p2_env_units/spawn-node-gw.service.d/84-qfile.conf"
  printf '[Service]\nEnvironmentFile=gw2.env\n' >"$p2_env_units/spawn-node-gw.service.d/85-relative.conf"
  ask "$p2/fallback.env"
  echo "QUOTED_OR_RELATIVE=$addr"
  # C escapes, as systemd decodes them, in and out of quotes.
  for p2_esc in 'X:\x311096' 'OCT:\0612096' 'U16:\u00313096' 'U32:\U000000314096' "SQ:'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:\\x317096'"; do
    case ${p2_esc#*:} in
    "'"*) printf '[Service]\nEnvironment=%s\n' "${p2_esc#*:}" ;;
    *) printf '[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:%s\n' "${p2_esc#*:}" ;;
    esac >"$p2_env_units/spawn-node-gw.service.d/86-escape.conf"
    ask "$p2/fallback.env"
    echo "${p2_esc%%:*}=$addr"
  done
  printf '[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=a\\sb OTHER=c\\sSPAWN_NODE_GATEWAY_LISTEN=d\n' \
    >"$p2_env_units/spawn-node-gw.service.d/86-escape.conf"
  ask "$p2/fallback.env"
  echo "S=<$addr>"
  # An escape systemd rejects drops its word and the rest of the line,
  # keeping the words before it.
  p2_n=1
  for p2_bad in '\q' '\ ' '\x00' '\400' '\x0g' '\u0000' '\U0000D800' '\U00110000'; do
    printf '[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:1800%s OTHER=%s SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:18999\n' \
      "$p2_n" "$p2_bad" >"$p2_env_units/spawn-node-gw.service.d/86-escape.conf"
    ask "$p2/fallback.env"
    echo "BAD $p2_bad $addr"
    p2_n=$((p2_n + 1))
  done
  # An assignment that is not valid UTF-8 is ignored, the line read on.
  printf '[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19001 SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:\\xff SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19003 SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:\\xc3\n' \
    >"$p2_env_units/spawn-node-gw.service.d/86-escape.conf"
  ask "$p2/fallback.env"
  echo "UTF8=$addr"
  p2_words=()
  for p2_line in "A=1 B=2\\" "A=1 'B=2" 'A=\u00e9'; do
    systemd_words "$p2_line" p2_words
    printf 'WORDS %s' "$p2_line"
    printf ' <%s>' "$(printf '%s' "${p2_words[@]}" | od -An -tx1 | tr -d ' \n')"
    echo
  done
  # An unquoted absolute path is read, `-` and specifiers as systemd reads
  # them (`%%` a literal %); one with a `..` component is not.
  printf '[Service]\nEnvironmentFile=-%%h/gw2.env\n' >"$p2_env_units/spawn-node-gw.service.d/90-file.conf"
  ask "$p2/fallback.env"
  echo "QFILE=$addr"
  printf '[Service]\nEnvironmentFile=%%h/gw3.env\n' >"$p2_env_units/spawn-node-gw.service.d/91-file.conf"
  ask "$p2/fallback.env"
  echo "QFILE2=$addr"
  printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:18444\n' >"$p2_env_home/gw%4.env"
  printf '[Service]\nEnvironmentFile=%%h/gw%%%%4.env\n' >"$p2_env_units/spawn-node-gw.service.d/92-percent.conf"
  ask "$p2/fallback.env"
  echo "PERCENT=$addr"
  mkdir -p "$p2_env_home/sub"
  printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:18555\n' >"$p2_env_home/gw5.env"
  printf '[Service]\nEnvironmentFile=-%%h/sub/../gw5.env\n' >"$p2_env_units/spawn-node-gw.service.d/93-dotdot.conf"
  ask "$p2/fallback.env"
  echo "DOTDOT=$addr"
  for addr in 0.0.0.0:9 "[::]:9" "[::0]:9" "[0:0:0:0:0:0:0:0]:9" :9 9 10.1.2.3:9 "[::1]:9" \
    "[fd00::1]:18096" "[2001:db8::42]:18096" "[::ffff:127.0.0.1]:18096"; do
    echo "URL $addr $(loopback_http_url "$addr" /p)"
  done
  for addr in "[fd00::1]:18096" "[2001:db8::42]:18096" "[::ffff:127.0.0.1]:18096" "[::0]:18096" "[::1]:18096" "[::]:18096"; do
    echo "KEYS $addr $(tcp_listen_keys "$addr")"
  done
  for addr in "::1:18096" "fd00::1:18096" "[fe80::1%lo]:18096" "[1::2::3]:18096" "[12345::1]:18096" "[::1.2.3]:18096" \
    "[::1]" "[::1]:0" "[::1]:65536" "[localhost]:18096" "[::1]:x"; do
    if keys=$(tcp_listen_keys "$addr"); then echo "ACCEPTED $addr $keys"; else echo "REJECTED $addr"; fi
  done
) >"$p2/env-setting.out" 2>&1
set -e
# /proc/net/tcp6's text of an IPv6 address, from Python's inet_pton.
p2_v6hex() {
  python3 -I -c 'import socket, struct, sys; print("".join("%08X" % w for w in struct.unpack("=4I", socket.inet_pton(socket.AF_INET6, sys.argv[1]))))' "$1"
}
p2_v4hex() {
  python3 -I -c 'import socket, struct, sys; print("%08X" % struct.unpack("=I", socket.inet_aton(sys.argv[1]))[0])' "$1"
}
for want in DEFAULT=127.0.0.1:18096 FALLBACK=127.0.0.3:1005 UNIT=127.0.0.1:18097 DROPIN=0.0.0.0:1002 \
  LATER=0.0.0.0:1003 FILE=127.0.0.2:1004 RESET=127.0.0.1:18096 \
  "SINGLE=[fd00::1]:18096" MIXED=127.0.0.1:19096 ESCAPED=127.0.0.1:19098 \
  QUOTED_OR_RELATIVE=127.0.0.1:19098 X=127.0.0.1:11096 OCT=127.0.0.1:12096 U16=127.0.0.1:13096 U32=127.0.0.1:14096 \
  SQ=127.0.0.1:17096 "S=<a b>" "BAD \q 127.0.0.1:18001" "BAD \  127.0.0.1:18002" "BAD \x00 127.0.0.1:18003" \
  "BAD \400 127.0.0.1:18004" "BAD \x0g 127.0.0.1:18005" "BAD \u0000 127.0.0.1:18006" "BAD \U0000D800 127.0.0.1:18007" \
  "BAD \U00110000 127.0.0.1:18008" UTF8=127.0.0.1:19003 "WORDS A=1 B=2\ <413d31>" "WORDS A=1 'B=2 <413d31>" \
  "WORDS A=\u00e9 <413dc3a9>" \
  "QFILE=[2001:db8::42]:18096" "QFILE2=[::ffff:127.0.0.1]:18096" PERCENT=127.0.0.1:18444 DOTDOT=127.0.0.1:18444 \
  "URL 0.0.0.0:9 http://127.0.0.1:9/p" "URL [::]:9 http://[::1]:9/p" "URL [::0]:9 http://[::1]:9/p" \
  "URL [0:0:0:0:0:0:0:0]:9 http://[::1]:9/p" "URL :9 http://127.0.0.1:9/p" \
  "URL 9 http://127.0.0.1:9/p" "URL 10.1.2.3:9 http://10.1.2.3:9/p" "URL [::1]:9 http://[::1]:9/p" \
  "URL [fd00::1]:18096 http://[fd00::1]:18096/p" "URL [2001:db8::42]:18096 http://[2001:db8::42]:18096/p" \
  "URL [::ffff:127.0.0.1]:18096 http://[::ffff:127.0.0.1]:18096/p" \
  "KEYS [fd00::1]:18096 $(p2_v6hex fd00::1):46B0" "KEYS [2001:db8::42]:18096 $(p2_v6hex 2001:db8::42):46B0" \
  "KEYS [::ffff:127.0.0.1]:18096 $(p2_v6hex ::ffff:127.0.0.1):46B0 $(p2_v4hex 127.0.0.1):46B0" \
  "KEYS [::0]:18096 $(p2_v6hex ::):46B0" "KEYS [::1]:18096 $(p2_v6hex ::1):46B0" "KEYS [::]:18096 $(p2_v6hex ::):46B0" \
  "REJECTED ::1:18096" "REJECTED fd00::1:18096" "REJECTED [fe80::1%lo]:18096" "REJECTED [1::2::3]:18096" \
  "REJECTED [12345::1]:18096" "REJECTED [::1.2.3]:18096" "REJECTED [::1]" "REJECTED [::1]:0" "REJECTED [::1]:65536" \
  "REJECTED [localhost]:18096" "REJECTED [::1]:x"; do
  check "read_unit_env_setting / loopback_http_url / tcp_listen_keys: $want" grep -qxF -- "$want" "$p2/env-setting.out"
done
check "tcp_listen_keys accepts no malformed address" bash -c '! grep -q "^ACCEPTED" "$1"' _ "$p2/env-setting.out"

# 6g-continued. A unit file's line ending in an odd number of backslashes
# continues on the next one (the backslash a space) before any directive
# is parsed, as systemd v257's config_parse() joins it; a `#` or `;` line
# inside a continuation is skipped and keeps it open; an even number of
# backslashes ends the line; a continuation open at the end of the file
# is a line too; a comment line never continues; a UTF-8 BOM is dropped
# where systemd drops it. In the C locale and in a UTF-8 one, with a
# non-ASCII byte on the continued line.
p2_utf8_loc=$(locale -a 2>/dev/null | grep -ixE 'c\.utf-?8|en_US\.utf-?8' | head -n 1 || true)
check "6g-continued: a UTF-8 locale is available (${p2_utf8_loc:-none})" [ -n "$p2_utf8_loc" ]
p2_cont_units=$p2/cont-units p2_cont_home=$p2/cont-home
mkdir -p "$p2_cont_units" "$p2_cont_home"
printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19105\n' >"$p2_cont_home/gwc.env"
# p2_cont_case <name> <unit file text (printf format)>
# shellcheck disable=SC2059
p2_cont_case() { printf "$2" >"$p2_cont_units/$1.service"; }
{
  p2_cont_case basic '[Service]\nEnvironment=OTHER=\303\251 \\\n  SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19096\n'
  p2_cont_case comments '[Service]\nEnvironment=OTHER=1 \\\n# a comment \\\n; another\n  SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19097\n'
  p2_cont_case even '[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19111 OTHER=a\\\\\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19102\n'
  p2_cont_case odd '[Service]\nEnvironment=OTHER=a\\\\\\\n SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19098\n'
  # The format ends in one backslash, no newline (a continuation open at EOF).
  # shellcheck disable=SC1003
  p2_cont_case eof '[Service]\nEnvironment=OTHER=1 \\\nSPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19099 \\'
  p2_cont_case swallow '[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19103 OTHER=1 \\\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19111\n'
  p2_cont_case cfirst '[Service]\n# Environment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19111 \\\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19104\n'
  p2_cont_case file '[Service]\nEnvironmentFile=\\\n-%%h/gwc.env\n'
  p2_cont_case crlf '[Service]\r\nEnvironment=OTHER=1 \\\r\n SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19106\r\n'
  # A UTF-8 BOM, as v257's config_parse() (conf-parser.c 358-371) drops it:
  # the comment check runs first, on the line as read; then the first line
  # starting with a BOM at its very first byte loses it, wherever that line
  # is (bom_seen is set only once one is found), and no later BOM is
  # dropped.
  p2_cont_case bom '\357\273\277[Service]\nEnvironment=OTHER=1 \\\n SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19096\n'
  p2_cont_case bomcrlf '\357\273\277[Service]\r\nEnvironment=OTHER=1 \\\r\n SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19096\r\n'
  p2_cont_case bomws '\357\273\277  [Service]\nEnvironment=OTHER=1 \\\n SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19096\n'
  p2_cont_case wsbom ' \357\273\277[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19111\n'
  p2_cont_case combom '# comment\n\357\273\277[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19096\n'
  p2_cont_case bomcomcont '\357\273\277# note \\\n[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19111\n'
  p2_cont_case bom2 '\357\273\277[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19098\n\357\273\277Environment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19111\n'
  p2_cont_case bomlate '[Service]\nEnvironment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19111\n\357\273\277Environment=SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:19099\n'
}
for p2_loc in C ${p2_utf8_loc:+"$p2_utf8_loc"}; do
  set +e
  (
    cd "$repo"
    export HOME=$p2_cont_home XDG_CONFIG_HOME=$p2_cont_home/.config SPAWN_LIVE=$p2_live SPAWN_UNIT_DIR=$p2_cont_units LC_ALL=$p2_loc
    # shellcheck source=deploy/deploy.sh
    . "$repo/deploy/deploy.sh"
    for p2_case in basic comments even odd eof swallow cfirst file crlf bom bomcrlf bomws wsbom combom bomcomcont bom2 bomlate; do
      read_unit_env_setting "$p2_case.service" "" SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 addr
      echo "$p2_case=$addr"
    done
  ) >"$p2/cont-$p2_loc.out" 2>&1
  set -e
  for want in basic=127.0.0.1:19096 comments=127.0.0.1:19097 even=127.0.0.1:19102 odd=127.0.0.1:19098 \
    eof=127.0.0.1:19099 swallow=127.0.0.1:19103 cfirst=127.0.0.1:19104 file=127.0.0.1:19105 crlf=127.0.0.1:19106 \
    bom=127.0.0.1:19096 bomcrlf=127.0.0.1:19096 bomws=127.0.0.1:19096 wsbom=127.0.0.1:18096 combom=127.0.0.1:19096 \
    bomcomcont=127.0.0.1:18096 bom2=127.0.0.1:19098 bomlate=127.0.0.1:19099; do
    check "6g-continued ($p2_loc): $want" grep -qxF -- "$want" "$p2/cont-$p2_loc.out"
  done
done

# 6h. Whose TCP socket a configured IPv6 address is (pid_listens_tcp):
# listeners of this host on [::1], on [::ffff:127.0.0.1] (an IPv6 socket,
# and an IPv4 socket on 127.0.0.1, as a Go front listens there) and on a
# global or unique-local IPv6 address of the host, where it has one and
# IPv6 at all; each counts for its own process and not for another.
# p2_listen <4|6> <host> <port file>: a listener on a free port (pid $!).
p2_listen() {
  python3 -I -c '
import os, socket, sys, time
s = socket.socket(socket.AF_INET6 if sys.argv[1] == "6" else socket.AF_INET, socket.SOCK_STREAM)
s.bind((sys.argv[2], 0))
s.listen(4)
open(sys.argv[3] + ".tmp", "w").write(str(s.getsockname()[1]))
os.rename(sys.argv[3] + ".tmp", sys.argv[3])
time.sleep(30)
' "$1" "$2" "$3" </dev/null >/dev/null 2>&1 &
}
p2_owns_tcp() {
  if (
    cd "$repo"
    # shellcheck source=deploy/deploy.sh
    . "$repo/deploy/deploy.sh"
    pid_listens_tcp "$1" "$2"
  ) >/dev/null 2>&1; then echo yes; else echo no; fi
}
p2_global6=$(awk '$4 == "00" && $1 !~ /^fe80/ { a = $1; print substr(a,1,4) ":" substr(a,5,4) ":" substr(a,9,4) ":" substr(a,13,4) ":" substr(a,17,4) ":" substr(a,21,4) ":" substr(a,25,4) ":" substr(a,29,4); exit }' /proc/net/if_inet6 2>/dev/null || true)
for p2_spec in "6 ::1 ::1" "6 ::ffff:127.0.0.1 ::ffff:127.0.0.1" "4 127.0.0.1 ::ffff:127.0.0.1" "6 ${p2_global6:-none} ${p2_global6:-none}"; do
  read -r p2_fam p2_bind p2_conf <<<"$p2_spec"
  rm -f "$p2/listen.port"
  if [ "$p2_bind" = none ]; then
    echo "skip (6h) no global or unique-local IPv6 address on this host"
    continue
  fi
  p2_listen "$p2_fam" "$p2_bind" "$p2/listen.port"
  p2_listener=$!
  for _ in $(seq 1 30); do
    [ ! -s "$p2/listen.port" ] || break
    sleep 0.1
  done
  if [ ! -s "$p2/listen.port" ]; then
    echo "skip (6h) no IPv$p2_fam listener on $p2_bind here"
  else
    p2_port=$(cat "$p2/listen.port")
    check "(6h) an IPv$p2_fam listener on $p2_bind is its process's at [$p2_conf]:port" \
      [ "$(p2_owns_tcp "$p2_listener" "[$p2_conf]:$p2_port")" = yes ]
    check "(6h) and not another process's" [ "$(p2_owns_tcp "$$" "[$p2_conf]:$p2_port")" = no ]
  fi
  kill "$p2_listener" >/dev/null 2>&1 || true
  wait "$p2_listener" 2>/dev/null || true
done
check "a deploy shell's SPAWN_NODE_GATEWAY_LISTEN never counts, nor a [Unit] Environment=" \
  bash -c '! grep -qE "29096|127\.0\.0\.9" "$1"' _ "$p2/env-setting.out"
check "read_unit_env_setting prints nothing of the files" \
  bash -c '! grep -q P2_ENV_LEAK_SENTINEL "$1"' _ "$p2/env-setting.out"

# 7. Read-only --check-phase2-cutover with SPAWN_SERVE_TOKEN in spawn.env creates no node-edge.env and leaks zero secrets.
mkdir -p "$p2_home/.config/spawn"
cat >"$p2_live/spawn.env" <<'EOF'
SPAWN_DATABASE_URL=postgres://u:P2_DB_LEAK_SENTINEL@127.0.0.1:5432/spawn
SPAWN_SERVE_TOKEN=P2_TOK_LEAK_SENTINEL
SPAWN_OTHER_VAR=stay_out
EOF
chmod 600 "$p2_live/spawn.env"
rm -f "$p2_home/.config/spawn/node-edge.env"
set +e
(
  cd "$repo"
  HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    bash "$repo/deploy/deploy.sh" --check-phase2-cutover "$repo/deploy/systemd"
) >"$p2/precheck-auth.out" 2>&1
p2_status=$?
set -e
check "--check-phase2-cutover passes when spawn.env has SPAWN_SERVE_TOKEN and node-edge.env is absent (status $p2_status)" \
  [ "$p2_status" -eq 0 ]
check "--check-phase2-cutover stays read-only (creates no node-edge.env)" \
  [ ! -e "$p2_home/.config/spawn/node-edge.env" ]
check "--check-phase2-cutover prints zero secret sentinels with spawn.env token" \
  bash -c '! grep -qE "P2_DB_LEAK_SENTINEL|P2_TOK_LEAK_SENTINEL" "$1"' _ "$p2/precheck-auth.out"

# 8. --check-phase2-cutover fails closed on DATABASE_URL in node-edge.env, symlink node-edge.env, or unwritable config dir.
printf 'SPAWN_DATABASE_URL=P2_DB_LEAK_SENTINEL\n' >"$p2_home/.config/spawn/node-edge.env"
set +e
(
  cd "$repo"
  HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    bash "$repo/deploy/deploy.sh" --check-phase2-cutover "$repo/deploy/systemd"
) >"$p2/precheck-bad-db.out" 2>&1
p2_status=$?
set -e
check "--check-phase2-cutover rejects DATABASE_URL in node-edge.env (status $p2_status)" [ "$p2_status" -ne 0 ]
check "--check-phase2-cutover prints zero secret sentinels on node-edge.env DB leak" \
  bash -c '! grep -qE "P2_DB_LEAK_SENTINEL|P2_TOK_LEAK_SENTINEL" "$1"' _ "$p2/precheck-bad-db.out"

rm -f "$p2_home/.config/spawn/node-edge.env"
ln -s /dev/null "$p2_home/.config/spawn/node-edge.env"
set +e
(
  cd "$repo"
  HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    bash "$repo/deploy/deploy.sh" --check-phase2-cutover "$repo/deploy/systemd"
) >"$p2/precheck-symlink.out" 2>&1
p2_status=$?
set -e
check "--check-phase2-cutover rejects symlink node-edge.env (status $p2_status)" [ "$p2_status" -ne 0 ]
rm -f "$p2_home/.config/spawn/node-edge.env"

if [ "$(id -u)" -ne 0 ]; then
  chmod 555 "$p2_home/.config/spawn"
  set +e
  (
    cd "$repo"
    HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
      XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
      bash "$repo/deploy/deploy.sh" --check-phase2-cutover "$repo/deploy/systemd"
  ) >"$p2/precheck-ro-dir.out" 2>&1
  p2_status=$?
  set -e
  chmod 755 "$p2_home/.config/spawn"
  check "--check-phase2-cutover rejects unwritable config dir when sync needed (status $p2_status)" \
    [ "$p2_status" -ne 0 ]
fi

# 9. go-uds cutover provisions node-edge.env with 0600 and ONLY SPAWN_SERVE_TOKEN.
p2_reset_state
for u in spawn-loop spawn-integrate spawn-serve.service spawn-node-gateway.service spawn-jev-relay.service spawn-jev-relay.path; do
  : >"$p2_state/$u.active"
done
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    P2_CREATE_CORE_SOCK=1 SPAWN_DEPLOY_EDGE_MODE=go-uds SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=5
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  check_phase2_cutover "$repo/deploy/systemd" &&
    sync_units_for_deploy "$repo/deploy/systemd" &&
    restart
  rc=$?
  if [ -f "$P2_CORE_PID" ]; then
    kill "$(cat "$P2_CORE_PID" 2>/dev/null || true)" >/dev/null 2>&1 || true
    rm -f "$P2_CORE_PID"
  fi
  exit "$rc"
) >"$p2/cutover-auth.out" 2>&1
p2_status=$?
set -e
check "go-uds cutover with SPAWN_SERVE_TOKEN succeeds (status $p2_status)" [ "$p2_status" -eq 0 ]
check "go-uds cutover created regular node-edge.env" \
  bash -c '[ -f "$1" ] && [ ! -L "$1" ]' _ "$p2_home/.config/spawn/node-edge.env"
p2_edge_mode=""
if [ -e "$p2_home/.config/spawn/node-edge.env" ]; then
  p2_edge_mode=$(stat -c %a "$p2_home/.config/spawn/node-edge.env" 2>/dev/null || stat -f %Lp "$p2_home/.config/spawn/node-edge.env")
fi
check "node-edge.env has strict 0600 permissions (got $p2_edge_mode)" [ "$p2_edge_mode" = "600" ]
check "node-edge.env contains SPAWN_SERVE_TOKEN" \
  grep -qx "SPAWN_SERVE_TOKEN=P2_TOK_LEAK_SENTINEL" "$p2_home/.config/spawn/node-edge.env"
check "node-edge.env excludes DATABASE_URL and unrelated spawn.env vars" \
  bash -c '! grep -qiE "DATABASE_URL|SPAWN_OTHER_VAR|P2_DB_LEAK_SENTINEL|spawn\.env" "$1"' _ "$p2_home/.config/spawn/node-edge.env"
check "go-uds cutover log prints zero secrets" \
  bash -c '! grep -qE "P2_DB_LEAK_SENTINEL|P2_TOK_LEAK_SENTINEL" "$1"' _ "$p2/cutover-auth.out"

# 10. Token rotation updates SPAWN_SERVE_TOKEN in place, preserves host edge overrides, and is idempotent.
printf 'SPAWN_SERVE_ADDRESS=0.0.0.0:8787\n' >>"$p2_home/.config/spawn/node-edge.env"
cat >"$p2_live/spawn.env" <<'EOF'
SPAWN_DATABASE_URL=postgres://u:P2_DB_LEAK_SENTINEL@127.0.0.1:5432/spawn
SPAWN_SERVE_TOKEN=P2_TOK_ROTATED_SENTINEL
EOF
chmod 600 "$p2_live/spawn.env"
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    SPAWN_DEPLOY_EDGE_MODE=go-uds
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  sync_node_edge_env
) >"$p2/sync-rotate.out" 2>&1
p2_status=$?
set -e
check "sync_node_edge_env rotates token cleanly (status $p2_status)" [ "$p2_status" -eq 0 ]
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    SPAWN_DEPLOY_EDGE_MODE=go-uds
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  sync_node_edge_env
) >"$p2/sync-idempotent.out" 2>&1
p2_status=$?
set -e
check "sync_node_edge_env second run is idempotent (status $p2_status)" [ "$p2_status" -eq 0 ]
check "sync_node_edge_env idempotent message reported" grep -q "already in sync (mode 0600)" "$p2/sync-idempotent.out"
check "node-edge.env preserves safe host override SPAWN_SERVE_ADDRESS" \
  grep -qx "SPAWN_SERVE_ADDRESS=0.0.0.0:8787" "$p2_home/.config/spawn/node-edge.env"
check "node-edge.env updated to rotated token once" \
  bash -c 'grep -qx "SPAWN_SERVE_TOKEN=P2_TOK_ROTATED_SENTINEL" "$1" && [ "$(grep -c "^SPAWN_SERVE_TOKEN=" "$1")" -eq 1 ]' _ "$p2_home/.config/spawn/node-edge.env"
check "node-edge.env rotation prints zero secrets" \
  bash -c '! grep -qE "P2_DB_LEAK_SENTINEL|P2_TOK_LEAK_SENTINEL|P2_TOK_ROTATED_SENTINEL" "$1" "$2"' _ "$p2/sync-rotate.out" "$p2/sync-idempotent.out"

# 11. Fail-closed when node-edge.env carries DATABASE_URL, and no-op when spawn.env has no token.
p2_reset_state
printf 'SPAWN_DATABASE_URL=P2_DB_LEAK_SENTINEL\n' >"$p2_home/.config/spawn/node-edge.env"
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID P2_FRONT_PY=$P2_FRONT_PY \
    P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK \
    SPAWN_DEPLOY_EDGE_MODE=go-uds
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  restart
) >"$p2/sync-refused.out" 2>&1
p2_status=$?
set -e
check "go-uds restart refuses DATABASE_URL in node-edge.env before calling systemctl (status $p2_status)" \
  bash -c '[ "$1" -ne 0 ] && [ ! -s "$2" ]' _ "$p2_status" "$P2_SYSTEMCTL_LOG"
check "refusal prints zero secrets" \
  bash -c '! grep -qE "P2_DB_LEAK_SENTINEL|P2_TOK_ROTATED_SENTINEL" "$1"' _ "$p2/sync-refused.out"

rm -f "$p2_home/.config/spawn/node-edge.env"
cat >"$p2_live/spawn.env" <<'EOF'
SPAWN_DATABASE_URL=postgres://u:P2_DB_LEAK_SENTINEL@127.0.0.1:5432/spawn
EOF
chmod 600 "$p2_live/spawn.env"
set +e
(
  cd "$repo"
  export HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    SPAWN_DEPLOY_EDGE_MODE=go-uds
  # shellcheck source=deploy/deploy.sh
  . "$repo/deploy/deploy.sh"
  sync_node_edge_env
) >"$p2/sync-notoken.out" 2>&1
p2_status=$?
set -e
check "sync_node_edge_env is a no-op when spawn.env has no SPAWN_SERVE_TOKEN (status $p2_status)" \
  bash -c '[ "$1" -eq 0 ] && [ ! -e "$2" ]' _ "$p2_status" "$p2_home/.config/spawn/node-edge.env"

p2_reset_state
rm -rf "$p2"

# ===========================================================================
# R5 static contract (always runs: no PG URL and no web/node_modules needed).
# Pins the Round 5 CR fixes in deploy/deploy.sh and systemd/README.md by
# exact text and ordering; the behavioral teeth live in the heavy suite
# below (R5 section) and in the dedicated fast harness.
# ===========================================================================
r5_deploy="$repo/deploy/deploy.sh"
r5_readme="$repo/deploy/systemd/README.md"

# Extract a top-level `name() { ... }` function body (the closing brace is
# column 0) to a temp file; callers grep/awk it. The extractor is heredoc
# aware: an embedded heredoc body (e.g. the R7 Python span parser with its
# column-0 `UNIT_US = { ... }` dict close) must not be mistaken for the
# function's closing brace. Here-strings (`<<<`) are not heredoc introducers
# and the tag regex cannot match them.
r5_func_body() { # <function-name> <out-file>
  awk -v fn="$1" '
    function heredoc_tag(line,   m) {
      if (match(line, /<<(-?[[:space:]]*)?['\''"]?[A-Za-z_][A-Za-z0-9_]*/)) {
        m = substr(line, RSTART, RLENGTH)
        gsub(/[^A-Za-z0-9_]/, "", m)
        return m
      }
      return ""
    }
    index($0, fn "() {") == 1 { in_fn=1; print; next }
    in_fn && htag != "" {
      print
      if ($0 == htag) htag=""
      next
    }
    in_fn {
      print
      t = heredoc_tag($0)
      if (t != "") { htag = t; next }
      if ($0 == "}") { exit }
    }
  ' "$r5_deploy" >"$2"
}
r5_tmpd=$(mktemp -d "${TMPDIR:-/tmp}/spawn-r5-static.XXXXXX")
# NOTE: the framework's `trap cleanup EXIT` above owns the EXIT trap; remove
# this block's temp dir explicitly at the end of the static section.

# --- R5-5: the owned-hold failure hint suggests the exact CAS release ------
check "R5-5 owned-hold hint format carries --source/--expect-hold" \
  grep -qF 'spawn mission release --source %s --expect-hold %s' "$r5_deploy"
check "R5-5 owned-hold printf passes deploy_hold_id as the expect-hold arg" \
  grep -qF '"$missions" "$deploy_hold_id" >&2' "$r5_deploy"

# --- R5-2: on_exit ordering: export/cutover rm -> failure restart block ->
# release_hold -> four .staged rm -> record_finished ------------------------
r5_oe_start=$(grep -n '^on_exit() {' "$r5_deploy" | head -1 | cut -d: -f1)
r5_oe_end=$(awk -v s="$r5_oe_start" 'NR>=s && $0=="}" { print NR; exit }' "$r5_deploy")
r5_oe_line() { # <fixed substring> -> first absolute line in on_exit or empty
  awk -v s="$r5_oe_start" -v e="$r5_oe_end" -v pat="$1" \
    'NR>=s && NR<=e && index($0,pat) { print NR; exit }' "$r5_deploy"
}
r5_oe_export=$(r5_oe_line 'rm -rf "$export_dir"')
r5_oe_cutover=$(r5_oe_line 'rm -rf "$cutover_dir"')
r5_oe_failblock=$(r5_oe_line 'if [ "$status" -ne 0 ] && [ "$stopped" = 1 ]')
r5_oe_complete=$(r5_oe_line 'complete_pending')
r5_oe_release=$(r5_oe_line 'release_hold')
r5_oe_stagedrm=$(r5_oe_line 'rm -rf "$live/bin/spawn.staged"')
r5_oe_record=$(r5_oe_line 'record_finished "$status"')
check "R5-2 on_exit has every ordered step" \
  bash -c 'for v in "$1" "$2" "$3" "$4" "$5" "$6" "$7"; do [ -n "$v" ] || exit 1; done' \
  _ "$r5_oe_export" "$r5_oe_cutover" "$r5_oe_failblock" "$r5_oe_complete" \
  "$r5_oe_release" "$r5_oe_stagedrm" "$r5_oe_record"
check "R5-2 on_exit: export/cutover cleanup precedes the failure block" \
  bash -c '[ "$1" -lt "$3" ] && [ "$2" -lt "$3" ]' \
  _ "$r5_oe_export" "$r5_oe_cutover" "$r5_oe_failblock"
check "R5-2 on_exit: failure block precedes release_hold" \
  bash -c '[ "$1" -lt "$2" ]' _ "$r5_oe_failblock" "$r5_oe_release"
check "R5-2 on_exit: release_hold precedes the four staged-artifact rm" \
  bash -c '[ "$1" -lt "$2" ]' _ "$r5_oe_release" "$r5_oe_stagedrm"
check "R5-2 on_exit: staged rm precedes record_finished" \
  bash -c '[ "$1" -lt "$2" ]' _ "$r5_oe_stagedrm" "$r5_oe_record"

# --- R5-4a: units_mode_pid strict read order and exactly one MainPID query -
r5_func_body units_mode_pid "$r5_tmpd/units_mode_pid.fn"
check "R5-4a units_mode_pid makes exactly one MainPID show query" \
  bash -c '[ "$(grep -cF "systemctl --user show -p MainPID --value spawn-integrate" "$1")" -eq 1 ]' \
  _ "$r5_tmpd/units_mode_pid.fn"
r5_ump_show=$(grep -nF 'systemctl --user show -p MainPID --value spawn-integrate' "$r5_tmpd/units_mode_pid.fn" | cut -d: -f1)
r5_ump_regex=$(grep -nF '[[ $pid =~ ^[1-9][0-9]*$ ]]' "$r5_tmpd/units_mode_pid.fn" | cut -d: -f1)
r5_ump_read=$(grep -nF 'IFS= read -r content <"$mode_file"' "$r5_tmpd/units_mode_pid.fn" | cut -d: -f1)
r5_ump_match=$(grep -nF '[ "$content" = "$pid units" ]' "$r5_tmpd/units_mode_pid.fn" | cut -d: -f1)
r5_ump_active=$(grep -nF 'systemctl --user is-active --quiet spawn-integrate' "$r5_tmpd/units_mode_pid.fn" | cut -d: -f1)
check "R5-4a units_mode_pid order: MainPID -> regex -> marker read -> exact match -> is-active" \
  bash -c '
    [ -n "$1" ] && [ -n "$2" ] && [ -n "$3" ] && [ -n "$4" ] && [ -n "$5" ] || exit 1
    [ "$1" -lt "$2" ] && [ "$2" -lt "$3" ] && [ "$3" -lt "$4" ] && [ "$4" -lt "$5" ]' \
  _ "$r5_ump_show" "$r5_ump_regex" "$r5_ump_read" "$r5_ump_match" "$r5_ump_active"

# --- R5-4b / R6-2: hold need sizing by stop mode ---------------------------
# R6-2: the plain `drain` branch is the ONLY remaining literal
# drain_secs + 600 sizing; the units branch uses effective_units_stop_secs.
check "R5-4b drain branch still sizes need as drain_secs+600 (exactly one)" \
  bash -c '[ "$(grep -cF "need_secs=\$((drain_secs + 600))" "$1")" -eq 1 ]' _ "$r5_deploy"
check "R5-4b the now path keeps the 600s need" \
  grep -qF 'need_secs=600' "$r5_deploy"

# --- R6-2: effective_units_stop_secs and the units-branch cap die -----------
check "R6-2 effective_units_stop_secs helper is defined" \
  grep -qE '^effective_units_stop_secs\(\) \{' "$r5_deploy"
r5_func_body effective_units_stop_secs "$r5_tmpd/eus.fn"
check "R6-2 own drain prefers the deploy environment variable" \
  grep -qF 'if [ "${SPAWN_INTEGRATE_DRAIN_SECS+set}" = set ]; then' "$r5_tmpd/eus.fn"
check "R6-2 own drain otherwise reads \$live/spawn.env" \
  grep -qF 'read_env_var_from_file "$live/spawn.env" SPAWN_INTEGRATE_DRAIN_SECS own_raw' "$r5_tmpd/eus.fn"
check "R6-2 unset/non-numeric own drain warns and falls back to 7200" \
  bash -c 'grep -qF "sizing the units hold with the integrator default 7200s" "$1" && grep -qF "own_drain=7200" "$1"' _ "$r5_tmpd/eus.fn"
check "R6-2 own window is own_drain + 60" \
  grep -qF 'own_window=$((own_drain + 60))' "$r5_tmpd/eus.fn"
check "R6-2 reads the live TimeoutStopUSec from systemd" \
  grep -qF 'systemctl --user show -p TimeoutStopUSec --value spawn-integrate' "$r5_tmpd/eus.fn"
check "R6-2 empty TimeoutStopUSec defaults to 7260" \
  bash -c 'grep -qF "units_size_timeout_secs=7260" "$1"' _ "$r5_tmpd/eus.fn"
check "R6-2 infinity fails closed" \
  grep -qF "TimeoutStopUSec is 'infinity'" "$r5_tmpd/eus.fn"
check "R8-3/R6-2 spans are parsed with exact Fraction ceiling via python3 -I" \
  bash -c 'grep -qF "python3 -I - \"\$raw\"" "$1" && grep -qF "from fractions import Fraction" "$1" && grep -qF "q, r = divmod(total_s.numerator, total_s.denominator)" "$1" && grep -qF "secs = q + (1 if r > 0 else 0)" "$1"' _ "$r5_tmpd/eus.fn"
check "R6-2 unparseable span dies" \
  grep -qF "could not parse spawn-integrate's TimeoutStopUSec" "$r5_tmpd/eus.fn"
check "R6-2 effective window is max(drain_secs, own_window, timeout)" \
  bash -c '
    grep -qF "local eff=\$drain_secs" "$1" &&
    grep -qF "[ \"\$own_window\" -gt \"\$eff\" ] && eff=\$own_window" "$1" &&
    grep -qF "[ \"\$units_size_timeout_secs\" -gt \"\$eff\" ] && eff=\$units_size_timeout_secs" "$1"' \
  _ "$r5_tmpd/eus.fn"
check "R6-2 units branch sizes need as effective + 600" \
  grep -qF 'need_secs=$((units_effective_stop_secs + 600))' "$r5_deploy"
check "R6-2 units over-cap die names the 86400 cap and every input basis" \
  grep -qF 'the units-mode landing hold needs ${need_secs}s, above the spawn hold cap of 86400s (${need_basis})' "$r5_deploy"
check "R6-2 Case-3 refusal names the need basis and renewal floor" \
  grep -qF 'renew it with SPAWN_SOURCE_HOLD_SECS at least $hold_ttl or shorten the drain/stop bounds named above' "$r5_deploy"

# --- R5-4c: stop_integrator units branch re-verifies first, refuses before
# any action, and uses a plain stop only (never stop_unit_now/SIGKILL) ------
r5_si_start=$(grep -n '^stop_integrator() {' "$r5_deploy" | head -1 | cut -d: -f1)
r5_si_branch=$(awk -v s="$r5_si_start" '
  NR>=s && $0 ~ /if \[ "\$deploy_stop_mode" = units \]/ { inb=1; start=NR }
  inb && NR>start && $0 == "  fi" { print start":"NR; exit }
' "$r5_deploy")
r5_si_bs=${r5_si_branch%%:*}; r5_si_be=${r5_si_branch##*:}
check "R5-4c stop_integrator has the units branch" \
  bash -c '[ -n "$1" ] && [ -n "$2" ]' _ "$r5_si_bs" "$r5_si_be"
awk -v s="$r5_si_bs" -v e="$r5_si_be" 'NR>=s && NR<=e' "$r5_deploy" >"$r5_tmpd/units-branch.fn"
check "R5-4c units branch re-runs units_mode_pid before any stop" \
  grep -qF 'current_pid=$(units_mode_pid 2>/dev/null) || current_pid=""' "$r5_tmpd/units-branch.fn"
check "R5-4c units drift refusal keeps the R3-H mode-change substring" \
  grep -qF "the integrator's gate mode changed between the hold decision and the stop" "$r5_tmpd/units-branch.fn"
check "R5-4c units branch issues exactly one plain systemctl stop" \
  bash -c '[ "$(grep -cF "systemctl --user stop spawn-integrate" "$1")" -eq 1 ]' _ "$r5_tmpd/units-branch.fn"
check "R5-4c units branch never calls stop_unit_now (no SIGKILL-first)" \
  bash -c '! grep -E "^[[:space:]]*stop_unit_now([[:space:]]|$)" "$1"' _ "$r5_tmpd/units-branch.fn"
check "R5-4c units branch keeps the gates-survive success phrase" \
  grep -qF "its gates run in systemd units of their own and keep running" "$r5_tmpd/units-branch.fn"
check "R5-4c units branch pins the strict marker MainPID in its say" \
  grep -qF 'strict marker match, MainPID $current_pid' "$r5_tmpd/units-branch.fn"
# The drain/now paths still use stop_unit_now (SIGKILL-first) exactly as before.
check "R5-4c drain/now paths retain stop_unit_now" \
  bash -c '[ "$(grep -cF "stop_unit_now" "$1")" -ge 3 ]' _ "$r5_deploy"

# --- R5-3: pending CAS staging helper and its guarded invocation ------------
check "R5-3 stage_pending_cas_binary helper is defined" \
  grep -qE '^stage_pending_cas_binary\(\) \{' "$r5_deploy"
r5_func_body stage_pending_cas_binary "$r5_tmpd/stage.fn"
check "R5-3 helper reads the two pending commits" \
  grep -qF 'read -r pending_from pending_head <"$pending"' "$r5_tmpd/stage.fn"
check "R5-3 helper refuses a dirty tree" \
  grep -qF 'the tree has uncommitted changes' "$r5_tmpd/stage.fn"
# R6-1: the helper archives the CHECKED-OUT HEAD (a CAS-capable tree), not the
# pending record's older pre-CAS head; the pending 40-hex names stay for
# validation/diagnostics only.
check "R6-1 helper resolves the checked-out HEAD full SHA" \
  grep -qF 'stage_head=$(git rev-parse HEAD)' "$r5_tmpd/stage.fn"
check "R6-1 helper abbreviates HEAD to 12 chars for SPAWN_BUILD_SHA" \
  grep -qF 'stage_short=$(git rev-parse --short=12 "$stage_head")' "$r5_tmpd/stage.fn"
check "R6-1 helper archives the checked-out HEAD into the export dir" \
  grep -qF 'git archive "$stage_head" | tar -x -m -C "$export_dir"' "$r5_tmpd/stage.fn"
check "R6-1 helper never archives the pending record head" \
  bash -c '! grep -qF "git archive \"\$pending_head\"" "$1"' _ "$r5_tmpd/stage.fn"
check "R6-1 staging say names both the HEAD and the pending head" \
  grep -qF 'staging a CAS-capable spawn binary from the checked-out HEAD $stage_head ($stage_short) to complete the pending deploy named $pending_head' "$r5_tmpd/stage.fn"
check "R5-3 helper runs the host cargo fetch" \
  grep -qF '( cd "$export_dir" && cargo fetch --locked -q )' "$r5_tmpd/stage.fn"
check "R5-3 helper registers sandbox rw/target and build SHA in a subshell" \
  bash -c '
    grep -qF "sandbox_rw \"\$export_dir\" \"\$target\"" "$1" &&
    grep -qF "sandbox_env CARGO_TARGET_DIR \"\$target\"" "$1" &&
    grep -qF "sandbox_env SPAWN_BUILD_SHA \"\$stage_short\"" "$1"' _ "$r5_tmpd/stage.fn"
check "R6-1 CAS-die names the archived HEAD" \
  grep -qF 'the pending recovery build of checked-out HEAD $stage_head produced a spawn without the hold CAS flags' "$r5_tmpd/stage.fn"
check "R5-3 helper runs the release build through the sandbox" \
  grep -qF 'sandbox_run "$export_dir" cargo build --release -q' "$r5_tmpd/stage.fn"
check "R5-3 helper copies the built binary to spawn.staged" \
  grep -qF 'cp "$target/release/spawn" "$live/bin/spawn.staged"' "$r5_tmpd/stage.fn"
# The helper's sandbox_run is indented inside its subshell: the repo-wide
# column-0 `sandbox_run "$export_dir` count stays exactly two (main build + web).
check "R5-3 exactly two column-0 sandbox_run export calls (guard count)" \
  bash -c '[ "$(grep -c "^sandbox_run \"\$export_dir" "$1")" -eq 2 ]' _ "$r5_deploy"
# The pending block invokes the helper only when hold_bin cannot resolve CAS,
# immediately before `hold_landings now`.
r5_pending_start=$(grep -n '^if \[ -f "\$pending" \]; then' "$r5_deploy" | head -1 | cut -d: -f1)
# Match the CALL lines only (leading whitespace + name + boundary), not the
# helper definition or the explanatory comments that mention the names.
r5_pending_stage=$(awk -v s="$r5_pending_start" 'NR>=s && $0 ~ /^[[:space:]]*stage_pending_cas_binary([[:space:]]|$)/ { print NR; exit }' "$r5_deploy")
r5_pending_holdnow=$(awk -v s="$r5_pending_start" 'NR>=s && $0 ~ /^[[:space:]]*hold_landings now([[:space:]]|$)/ { print NR; exit }' "$r5_deploy")
r5_pending_cond=$(awk -v s="$r5_pending_start" -v e="$r5_pending_stage" 'NR>=s && NR<=e && index($0,"if ! hold_bin >/dev/null 2>&1; then") { print NR; exit }' "$r5_deploy")
check "R5-3 pending block calls the staging helper before hold_landings now" \
  bash -c '[ -n "$1" ] && [ -n "$2" ] && [ "$1" -lt "$2" ]' \
  _ "$r5_pending_stage" "$r5_pending_holdnow"
check "R5-3 staging is conditioned on hold_bin failing (condition line precedes the call)" \
  bash -c '[ -n "$1" ] && [ -n "$2" ] && [ "$1" -lt "$2" ]' \
  _ "$r5_pending_cond" "$r5_pending_stage"

# --- R5-4d: the systemd README documents the new units semantics ------------
check "R5-4d README documents the strict units_mode_pid read order" \
  grep -qF 'units_mode_pid' "$r5_readme"
check "R5-4d README documents one MainPID show query" \
  grep -qF 'systemctl --user show -p MainPID --value spawn-integrate' "$r5_readme"
# R6-4: the units need is now the effective-window formula, not the old
# drain_secs+600 claim.
check "R6-4 README documents the effective_units_stop_secs + 600 units need" \
  grep -qF '`effective_units_stop_secs + 600`' "$r5_readme"
check "R6-4 README documents the max() input formula" \
  grep -qF 'max(SPAWN_DEPLOY_DRAIN_SECS, SPAWN_INTEGRATE_DRAIN_SECS + 60, TimeoutStopUSec ceiling)' "$r5_readme"
check "R6-4 README states the default need is 7860s with 4200 refused/8000 accepted" \
  grep -qF 'hold need is
  **7860 s**; a manual hold of 4200 s is refused and one of 8000 s is
  accepted' "$r5_readme"
check "R6-4 README documents the 86000 -> 86660 cap refusal" \
  grep -qF 'SPAWN_INTEGRATE_DRAIN_SECS=86000` yields eff 86060 and need 86660' "$r5_readme"
check "R6-4 README states units-mode SIGTERM exits at once (term_drains !units)" \
  grep -qF 'ends the integrator **at once**' "$r5_readme"
check "R6-4 README cites the integrate.rs term_drains condition" \
  grep -qF 'term_drains = (OnTerm == Drain) && !units && (mode == Loop)' "$r5_readme"
check "R5-4d README documents the plain units stop (no SIGKILL)" \
  grep -qF 'issues only a plain' "$r5_readme"
check "R6-4 README no longer claims the units SIGTERM is a graceful drain" \
  bash -c '! grep -qF "still a graceful drain of the integrator itself" "$1"' _ "$r5_readme"
check "R5-4d README documents drift/inactive refusal before touching the unit" \
  grep -qF 'issues **no** `systemctl stop`/`kill` at all' "$r5_readme"
check "R6-1 README documents HEAD-archive pending recovery with old pre-CAS names" \
  grep -qF 'archives the **checked-out HEAD** (`git archive' "$r5_readme"

# --- R6-3: on_exit is best-effort end-to-end under set -e -------------------
r5_func_body on_exit "$r5_tmpd/onexit.fn"
check "R6-3 on_exit runs set +e immediately after capturing status" \
  bash -c '
    grep -qF "local status=\$?" "$1" &&
    [ "$(grep -nF "local status=\$?" "$1" | head -1 | cut -d: -f1)" -lt "$(grep -nF "set +e" "$1" | head -1 | cut -d: -f1)" ]' \
  _ "$r5_tmpd/onexit.fn"
check "R6-3 on_exit export rm is guarded with || true" \
  grep -qF 'rm -rf "$export_dir" || true' "$r5_tmpd/onexit.fn"
check "R6-3 on_exit cutover rm is conditional and guarded" \
  grep -qF '[ -z "${cutover_dir-}" ] || rm -rf "$cutover_dir" || true' "$r5_tmpd/onexit.fn"
check "R6-3 on_exit release_hold is guarded" \
  grep -qF 'release_hold || true' "$r5_tmpd/onexit.fn"
check "R6-3 on_exit four-artifact staged rm is guarded" \
  grep -qF 'rm -rf "$live/bin/spawn.staged" "$live/bin/spawn-hc.staged" "$live/bin/spawn-node-gateway.staged" "$live/web.staged" || true' "$r5_tmpd/onexit.fn"
check "R6-3 on_exit record_finished is guarded" \
  grep -qF 'record_finished "$status" || true' "$r5_tmpd/onexit.fn"
check "R6-3 on_exit still restarts stopped services on failure" \
  grep -qF 'restarting the services' "$r5_tmpd/onexit.fn"

# --- The heavy R5/R6 behavioral sections are present in this file -----------
check "R5 test-deploy.sh contains the heavy units stop-only scenario" \
  grep -qF 'r5-heavy-units-stop-only' "$repo/deploy/test-deploy.sh"
check "R5 test-deploy.sh contains the heavy drift/inactive refusal scenario" \
  grep -qF 'r5-heavy-units-drift' "$repo/deploy/test-deploy.sh"
check "R5 test-deploy.sh contains the heavy pending-staging scenario" \
  grep -qF 'r5-heavy-pending-stage' "$repo/deploy/test-deploy.sh"
check "R6 test-deploy.sh contains the old-head pending archive scenario" \
  grep -qF 'r6-heavy-pending-old-head' "$repo/deploy/test-deploy.sh"
check "R6 test-deploy.sh contains the units hold sizing scenario" \
  grep -qF 'r6-heavy-units-hold-sizing' "$repo/deploy/test-deploy.sh"
check "R6 test-deploy.sh contains the on_exit rm-fault scenario" \
  grep -qF 'r6-heavy-onexit-rm-fault' "$repo/deploy/test-deploy.sh"

echo "== R7 static pins: strict TimeoutStopUSec parser, show rc, octal-safe drain, README signal truth =="
R7_DEPLOY="$repo/deploy/deploy.sh"
R7_README="$repo/deploy/systemd/README.md"
r7_parser="$scratch/r7-parser.py"
check "R7 pin: deploy/deploy.sh passes bash -n" bash -n "$R7_DEPLOY"
check "R7 pin: deploy/test-deploy.sh passes bash -n" bash -n "$repo/deploy/test-deploy.sh"
awk '/python3 -I - "\$raw" <<.PY./{f=1;next} f&&/^PY$/{f=0} f' "$R7_DEPLOY" >"$r7_parser"
check "R7 pin: the embedded R7 parser extracts and is valid ASCII Python" \
  python3 -I -c 'import ast,sys; ast.parse(open(sys.argv[1],encoding="ascii").read())' "$r7_parser"
r7_parser_expect() { # <span> <expected-seconds|REJECT> [env assignments...]
  local span=$1 want=$2; shift 2
  local got rc=0
  got=$(env "$@" python3 -I "$r7_parser" "$span" 2>/dev/null) || rc=$?
  if [ "$want" = REJECT ]; then
    check "R7 parser rejects span [$span] (rc=$rc)" [ "$rc" -ne 0 ]
  else
    check "R7 parser span [$span] -> $want (got '${got:-<none>}', rc=$rc)" \
      bash -c '[ "$1" = 0 ] && [ "$2" = "$3" ]' _ "$rc" "$got" "$want"
  fi
}
# Pinned R7-1 cases from the Round 7 brief plus the full unit table.
r7_parser_expect '1w 1h' 608400
r7_parser_expect '2h 1min' 7260
r7_parser_expect '500ms' 1
r7_parser_expect '1min 30s' 90
r7_parser_expect '1s' 1
r7_parser_expect '7260' 7260
r7_parser_expect '1w' 604800
r7_parser_expect '1M' 2629800
r7_parser_expect '1y' 31557600
r7_parser_expect '1d' 86400
r7_parser_expect '1h' 3600
r7_parser_expect '1m' 60
r7_parser_expect '1ns' 1
r7_parser_expect '500us' 1
r7_parser_expect '1500msec' 2
r7_parser_expect '2seconds' 2
r7_parser_expect '500µs' 1
r7_parser_expect '500μs' 1
# The parser source is ASCII escapes; runtime micro chars must survive a C locale.
r7_parser_expect '500µs' 1 LC_ALL=C LANG=C
r7_parser_expect '1w 1h' 608400 LC_ALL=C LANG=C
r7_parser_expect '2h bogus' REJECT
r7_parser_expect '0s' REJECT
r7_parser_expect '0' REJECT
r7_parser_expect '2h 30' REJECT
r7_parser_expect '100x' REJECT
r7_parser_expect '2h!' REJECT
r7_parser_expect '2h30x' REJECT
r7_parser_expect '' REJECT
# R7-2: a nonzero systemctl show rc is captured and dies before the integrator
# is touched; the old collapse-to-empty-stdout idiom is gone.
check "R7-2 pin: systemctl show rc is captured explicitly" \
  grep -Fq 'raw=$(systemctl --user show -p TimeoutStopUSec --value spawn-integrate 2>/dev/null) || show_rc=$?' "$R7_DEPLOY"
check "R7-2 pin: nonzero show rc dies with the read-failure message" \
  grep -Fq 'could not read spawn-integrate'"'"'s TimeoutStopUSec from systemctl --user show (exit $show_rc)' "$R7_DEPLOY"
check "R7-2 pin: the old show-or-empty collapse idiom is removed" \
  bash -c '! grep -Fq "TimeoutStopUSec --value spawn-integrate 2>/dev/null) || raw=\"\"" "$1"' _ "$R7_DEPLOY"
# R8-3: the parser uses exact fractions.Fraction seconds factors (the
# precision-capped Decimal context that rounded away sub-1e-60 remainders is
# gone), with the full systemd.time unit table including the years factor.
check "R8-3 pin: parser uses fractions.Fraction exact rational arithmetic" \
  grep -Fq 'from fractions import Fraction' "$R7_DEPLOY"
check "R8-3 pin: the Decimal/prec-60 parser is removed" \
  bash -c '! grep -Fq "getcontext().prec = 60" "$1" && ! grep -Fq "from decimal import Decimal" "$1"' _ "$R7_DEPLOY"
check "R8-3 pin: parser has the full systemd.time unit table (years Fraction factor)" \
  grep -Fq '"years": Fraction(31557600)' "$R7_DEPLOY"
check "R8-3 pin: ns factor is an exact 1/1e9 Fraction" \
  grep -Fq '"ns": Fraction(1, 1000000000)' "$R7_DEPLOY"
check "R7-1 pin: parser guards a >9-digit ceiling" \
  grep -Fq 'if [ "${#parsed}" -gt 9 ]; then' "$R7_DEPLOY"
check "R7-1 pin: the old loose re.findall span parser is removed" \
  bash -c '! grep -q "re.findall" "$1"' _ "$R7_DEPLOY"
# R7-3: octal-safe leading-zero strip and the 9-digit guard/default.
check "R7-3 pin: leading zeros are stripped with the parameter-expansion idiom" \
  grep -Fq 'own_trimmed=${own_raw#"${own_raw%%[!0]*}"}' "$R7_DEPLOY"
check "R7-3 pin: >9-digit drain value dies before arithmetic" \
  grep -Fq 'elif [ "${#own_trimmed}" -gt 9 ]; then' "$R7_DEPLOY"
check "R7-3 pin: zero/empty drain falls back to the integrator default 7200" \
  grep -Fq "sizing the units hold with the integrator default 7200s" "$R7_DEPLOY"
# R7-4: README states the true SIGUSR1-before-mode / SIGTERM-children-only contract.
check "R7-4 pin: README says SIGUSR1 is registered before gate-mode choice" \
  grep -Fq 'registers the SIGUSR1 drain flag' "$R7_README"
check "R7-4 pin: README says the SIGTERM drain alias is children-only" \
  grep -Fq 'that is, only in `children`' "$R7_README"
check "R7-4 pin: the old false no-SIGUSR1 claim is removed" \
  bash -c '! grep -Fq "no SIGTERM/SIGUSR1 drain request is installed" "$1"' _ "$R7_README"
check "R7-4 pin: README documents the strict systemd.time(7) grammar" \
  grep -Fq 'strict full-string systemd.time(7) parser' "$R7_README"
echo "== R7 static pins done =="

# ===========================================================================
# R8 static + behavioral contract (Codex High CR R7: 1 P1 + 3 P2)
#   R8-1 persisted SPAWN_INTEGRATE_DRAIN_SECS fail-closed validation at two
#   sites + caller-env capture/restore precedence + read_env found flag;
#   R8-2 end-only trim_ends replaces both tr -d '\r' | sed pipelines;
#   R8-3 fractions.Fraction exact ceiling (tiny-ns remainder tooth);
#   R8-4 README truth.
# ===========================================================================
echo "== R8 static pins: persisted drain validator, end-only trim, Fraction parser =="
r8_deploy="$R7_DEPLOY"
r8_readme="$R7_README"
r8_parser="$r5_tmpd/r8-parser.py"
awk '/python3 -I - "\$raw" <<.PY./{f=1;next} f&&/^PY$/{f=0} f' "$r8_deploy" >"$r8_parser"
check "R8 pin: the Fraction parser extracts and is valid ASCII Python" \
  python3 -I -c 'import ast,sys; ast.parse(open(sys.argv[1],encoding="ascii").read())' "$r8_parser"
r8_parser_expect() { # <span> <expected-seconds|REJECT> [env assignments...]
  local span=$1 want=$2; shift 2
  local got rc=0
  got=$(env "$@" python3 -I "$r8_parser" "$span" 2>/dev/null) || rc=$?
  if [ "$want" = REJECT ]; then
    check "R8 parser rejects span [$span] (rc=$rc)" [ "$rc" -ne 0 ]
  else
    check "R8 parser span [$span] -> $want (got '${got:-<none>}', rc=$rc)" \
      bash -c '[ "$1" = 0 ] && [ "$2" = "$3" ]' _ "$rc" "$got" "$want"
  fi
}
# The R8-3 regression tooth: 85800s plus 0.<63 zeros>1ns must ceiling to
# 85801 under exact Fraction arithmetic; the prec-60 Decimal parser rounded
# that remainder away and returned 85800.
r8_tiny_ns=$(printf '0.%063d1' 0)
check "R8 tooth fixture: tiny-ns decimal is 0. + 63 zeros + 1 (64 frac digits)" \
  bash -c '[[ "$1" =~ ^0\.[0-9]{64}$ ]]' _ "$r8_tiny_ns"
r8_parser_expect "85800s ${r8_tiny_ns}ns" 85801
r8_parser_expect '85800s 1ns' 85801
r8_parser_expect '0.5s' 1
r8_parser_expect '0.999s' 1
r8_parser_expect $'2\rh' REJECT
r8_parser_expect $'2h\r 1min' REJECT
r8_parser_expect $'2h\r' 7200
r8_parser_expect '500µs' 1 LC_ALL=C LANG=C

# Extract the R8 helper bodies for static pins and the behavioral
# selftest (deploy.sh returns at the sourced guard before these definitions
# are reached when sourced, so the bodies are extracted, not sourced whole).
# R13: read_env_var_from_file delegates to the unified checked_env_python
# engine (--get NUL tokens), so the engine body is concatenated into
# r8-helpers.fn too; the original 32 R8 cases then exercise the real reader
# against the real four-mode engine, including the interior-CR tooth.
r5_func_body trim_ends "$r5_tmpd/r8-trim.fn"
r5_func_body checked_env_python "$r5_tmpd/r8-py.fn"
r5_func_body read_env_var_from_file "$r5_tmpd/r8-read.fn"
r5_func_body validate_persisted_integrate_drain_secs "$r5_tmpd/r8-validate.fn"
r5_func_body effective_units_stop_secs "$r5_tmpd/eus-r8.fn"
cat "$r5_tmpd/r8-trim.fn" "$r5_tmpd/r8-py.fn" "$r5_tmpd/r8-read.fn" "$r5_tmpd/r8-validate.fn" >"$r5_tmpd/r8-helpers.fn"

check "R8-2 pin: trim_ends is defined at column 0" \
  grep -qE '^trim_ends\(\) \{' "$r8_deploy"
check "R8-2 pin: trim_ends uses the mandated leading-strip expansion idiom" \
  grep -qF 'val=${val#"${val%%[![:space:]]*}"}' "$r5_tmpd/r8-trim.fn"
check "R8-2 pin: trim_ends uses the mandated trailing-strip expansion idiom" \
  grep -qF 'val=${val%"${val##*[![:space:]]}"}' "$r5_tmpd/r8-trim.fn"
check "R8-1 pin: read_env_var_from_file takes the optional 4th found_var" \
  grep -qF 'local file=$1 key=$2 out_var=$3 found_var=${4-}' "$r5_tmpd/r8-read.fn"
check "R8-1 pin: reader writes the found flag out-param" \
  grep -qF 'printf -v "$found_var"' "$r5_tmpd/r8-read.fn"
check "R8-1 pin: validate_persisted_integrate_drain_secs is defined" \
  grep -qE '^validate_persisted_integrate_drain_secs\(\) \{' "$r8_deploy"
check "R8-1 pin: validator reads the persisted key with file_raw/file_found" \
  grep -qF 'read_env_var_from_file "$env_file" SPAWN_INTEGRATE_DRAIN_SECS file_raw file_found' "$r5_tmpd/r8-validate.fn"
check "R8-1 pin: validator also checks the startup capture globals" \
  bash -c 'grep -qF "persisted_integrate_drain_set" "$1" && grep -qF "persisted_integrate_drain_val" "$1"' _ "$r5_tmpd/r8-validate.fn"
check "R8-1 pin: validator requires base-10 digits after end trimming" \
  grep -qF '[[ ! $trimmed =~ ^[0-9]+$ ]]' "$r5_tmpd/r8-validate.fn"
check "R8-1 pin: validator enforces the 1..86400 bound" \
  grep -qF '[ "$norm" -lt 1 ] || [ "$norm" -gt 86400 ]' "$r5_tmpd/r8-validate.fn"
check "R8-1 pin: validator rejects more than 9 digits" \
  grep -qF '[ "${#norm}" -gt 9 ]' "$r5_tmpd/r8-validate.fn"
check "R8-1 pin: validator die names the key, the 1..86400 rule and untouched integrator" \
  bash -c 'grep -qF "SPAWN_INTEGRATE_DRAIN_SECS=" "$1" && grep -qF "1..86400" "$1" && grep -qF "the integrator was not touched" "$1"' _ "$r5_tmpd/r8-validate.fn"
check "R8-1 pin: validator is called exactly twice as a statement (early + hold_landings)" \
  bash -c '[ "$(grep -cE "^[[:space:]]*validate_persisted_integrate_drain_secs$" "$1")" -eq 2 ]' _ "$r8_deploy"
check "R8-1 pin: caller drain env is captured with the +set form" \
  grep -qF 'integrate_drain_env=${SPAWN_INTEGRATE_DRAIN_SECS+set}' "$r8_deploy"
check "R8-1 pin: caller drain value is captured with the - default form" \
  grep -qF 'integrate_drain_env_val=${SPAWN_INTEGRATE_DRAIN_SECS-}' "$r8_deploy"
check "R8-1 pin: caller drain var is unset before sourcing spawn.env" \
  grep -qF 'unset SPAWN_INTEGRATE_DRAIN_SECS' "$r8_deploy"
check "R8-1 pin: persisted drain globals are captured right after sourcing" \
  bash -c 'grep -qF "persisted_integrate_drain_set=${SPAWN_INTEGRATE_DRAIN_SECS+set}" "$1" && grep -qF "persisted_integrate_drain_val=${SPAWN_INTEGRATE_DRAIN_SECS-}" "$1"' _ "$r8_deploy"
check "R8-1 pin: caller drain value is restored after sourcing (caller wins)" \
  grep -qF 'export SPAWN_INTEGRATE_DRAIN_SECS=$integrate_drain_env_val' "$r8_deploy"
check "R8-2 pin: own drain now trims via trim_ends" \
  grep -qF 'trim_ends "${own_raw-}" own_raw' "$r5_tmpd/eus-r8.fn"
check "R8-2 pin: TimeoutStopUSec now trims via trim_ends" \
  grep -qF 'trim_ends "$raw" raw' "$r5_tmpd/eus-r8.fn"
check "R8-2 pin: effective_units_stop_secs contains zero tr -d calls (comments stripped)" \
  bash -c 'grep -vE "^[[:space:]]*#" "$1" | grep -qF "tr -d" && exit 1 || exit 0' _ "$r5_tmpd/eus-r8.fn"
check "R8-2 pin: no CR-deleting tr -d pipeline remains anywhere in deploy.sh" \
  bash -c 'grep -nF "tr -d" "$1" | grep -qF "\\r" && exit 1 || exit 0' _ "$r8_deploy"
check "R8-4 pin: README documents exact fractions.Fraction ceiling" \
  grep -qF 'fractions.Fraction' "$r8_readme"
check "R8-4 pin: README documents the 85800+tiny-ns -> 85801 tooth" \
  grep -qF '85801 s' "$r8_readme"
check "R8-4 pin: README documents the persisted 1..=86400 rule" \
  grep -qF '`1..=86400`' "$r8_readme"
check "R8-4 pin: README documents the second validation at hold_landings top" \
  grep -qF 'and again at the top of' "$r8_readme"
check "R8-4 pin: README documents trim_ends end-only trimming" \
  grep -qF 'trim_ends' "$r8_readme"
check "R8-4 pin: README documents interior-CR rejection" \
  grep -qF 'interior CR' "$r8_readme"
check "R8-4 pin: README states the deploy never uses the CR-deleting tr pipeline" \
  grep -qF "never uses \`tr -d" "$r8_readme"
check "R8-4 pin: README documents invocation-env precedence" \
  grep -qF 'caller precedence wins' "$r8_readme"
check "R8-4 pin: README keeps the 86000 -> 86660 refusal example" \
  grep -qF 'SPAWN_INTEGRATE_DRAIN_SECS=86000` yields eff 86060 and need 86660' "$r8_readme"

# Behavioral selftest of the extracted helpers: real bash execution of
# trim_ends / read_env_var_from_file / validate_persisted_integrate_drain_secs
# with a stub die (exit 42 marks the fail-closed path).
cat >"$r5_tmpd/r8-selftest.sh" <<'R8SELF'
#!/usr/bin/env bash
# R8 helper behavioral selftest (generated by deploy/test-deploy.sh).
set -u
helpers=$1
work=$2
mkdir -p "$work/live"
# shellcheck disable=SC1090
. "$helpers"
die() { printf 'DIE:%s\n' "$*" >&2; exit 42; }
r8_fail=0
r8_ok() { printf 'r8selftest ok: %s\n' "$1"; }
r8_bad() { printf 'r8selftest FAIL: %s\n' "$*" >&2; r8_fail=1; }
r8_eq() { # <desc> <expected> <actual>
  if [ "$2" = "$3" ]; then r8_ok "$1"; else r8_bad "$1: expected <$2> got <$3>"; fi
}

# --- trim_ends: end-only whitespace, interior bytes survive ---------------
v=$'  hello  \t'; trim_ends "$v" t; r8_eq "trim strips leading/trailing spaces and tabs" hello "$t"
v=$'2h\r'; trim_ends "$v" t; r8_eq "trim strips a trailing CR" 2h "$t"
v=$'\r\n  x\r\n'; trim_ends "$v" t; r8_eq "trim strips CR/LF/space ends" x "$t"
v=$'2\rh'; trim_ends "$v" t; r8_eq "trim preserves an interior CR" $'2\rh' "$t"
v='   '; trim_ends "$v" t; r8_eq "trim of all whitespace is empty" "" "$t"
v='no-space'; trim_ends "$v" t; r8_eq "trim leaves plain text unchanged" no-space "$t"
v=$'\t'; trim_ends "$v" t; r8_eq "trim of a lone tab is empty" "" "$t"

# --- read_env_var_from_file: value + 4th found flag ----------------------
f="$work/spawn.env"
printf 'SPAWN_INTEGRATE_DRAIN_SECS=7200\n' >"$f"
v="INIT"; found="INIT"
read_env_var_from_file "$f" SPAWN_INTEGRATE_DRAIN_SECS v found
r8_eq "reader returns the assigned value" 7200 "$v"
r8_eq "reader found flag is 1 for a present assignment" 1 "$found"
printf 'SPAWN_INTEGRATE_DRAIN_SECS=\n' >"$f"
read_env_var_from_file "$f" SPAWN_INTEGRATE_DRAIN_SECS v found
r8_eq "reader empty assignment yields empty value" "" "$v"
r8_eq "reader empty assignment still sets found=1" 1 "$found"
printf 'OTHER_KEY=1\n' >"$f"
read_env_var_from_file "$f" SPAWN_INTEGRATE_DRAIN_SECS v found
r8_eq "reader absent key yields empty value" "" "$v"
r8_eq "reader absent key sets found=0" 0 "$found"
printf "SPAWN_INTEGRATE_DRAIN_SECS='2\r0'\n" >"$f"
read_env_var_from_file "$f" SPAWN_INTEGRATE_DRAIN_SECS v found
r8_eq "reader peels quotes and keeps an interior CR" $'2\r0' "$v"
r8_eq "reader found the quoted interior-CR value" 1 "$found"
printf 'SPAWN_INTEGRATE_DRAIN_SECS=7200\nSPAWN_INTEGRATE_DRAIN_SECS=86400\n' >"$f"
read_env_var_from_file "$f" SPAWN_INTEGRATE_DRAIN_SECS v found
r8_eq "reader last match wins" 86400 "$v"

# --- validate_persisted_integrate_drain_secs ------------------------------
r8_expect_die() { # <desc> <file-bytes printf format> [pset] [pval]
  local desc=$1 fmt=$2 pset=${3-} pval=${4-} rc=0 out
  printf '%b' "$fmt" >"$work/live/spawn.env"
  out=$(
    live="$work/live"
    persisted_integrate_drain_set="$pset"
    persisted_integrate_drain_val="$pval"
    validate_persisted_integrate_drain_secs 2>&1
  ) || rc=$?
  if [ "$rc" -eq 42 ] && printf '%s' "$out" | grep -q 'SPAWN_INTEGRATE_DRAIN_SECS' \
     && printf '%s' "$out" | grep -q '1..86400' \
     && printf '%s' "$out" | grep -q 'integrator was not touched'; then
    r8_ok "$desc"
  else
    r8_bad "$desc: expected die 42 naming key/1..86400/untouched, got rc=$rc out=$(printf '%s' "$out" | tr '\r' '?')"
  fi
}
r8_expect_ok() { # <desc> <file-bytes printf format> [pset] [pval]
  local desc=$1 fmt=$2 pset=${3-} pval=${4-} rc=0 out
  printf '%b' "$fmt" >"$work/live/spawn.env"
  out=$(
    live="$work/live"
    persisted_integrate_drain_set="$pset"
    persisted_integrate_drain_val="$pval"
    validate_persisted_integrate_drain_secs 2>&1
  ) || rc=$?
  if [ "$rc" -eq 0 ]; then r8_ok "$desc"; else r8_bad "$desc: expected rc0, got rc=$rc out=$out"; fi
}
r8_expect_die "validator dies on persisted 0000" 'SPAWN_INTEGRATE_DRAIN_SECS=0000\n'
r8_expect_die "validator dies on persisted empty assignment" 'SPAWN_INTEGRATE_DRAIN_SECS=\n'
r8_expect_die "validator dies on persisted bogus" 'SPAWN_INTEGRATE_DRAIN_SECS=bogus\n'
r8_expect_die "validator dies on persisted 86401" 'SPAWN_INTEGRATE_DRAIN_SECS=86401\n'
r8_expect_die "validator dies on persisted 10-digit value" 'SPAWN_INTEGRATE_DRAIN_SECS=9999999999\n'
r8_expect_die "validator dies on persisted interior CR inside quotes" "SPAWN_INTEGRATE_DRAIN_SECS='2\r0'\n"
r8_expect_die "capture-only 0000 dies when the file lacks the key" 'OTHER=1\n' set 0000
r8_expect_die "capture 86401 dies alongside a valid fresh file" 'SPAWN_INTEGRATE_DRAIN_SECS=7200\n' set 86401
r8_expect_ok "validator accepts persisted 7200" 'SPAWN_INTEGRATE_DRAIN_SECS=7200\n'
r8_expect_ok "validator normalizes persisted 070000 to 70000 and accepts" 'SPAWN_INTEGRATE_DRAIN_SECS=070000\n'
r8_expect_ok "validator accepts persisted 86400 (upper bound)" 'SPAWN_INTEGRATE_DRAIN_SECS=86400\n'
r8_expect_ok "validator accepts persisted 1 (lower bound)" 'SPAWN_INTEGRATE_DRAIN_SECS=1\n'
r8_expect_ok "validator accepts 9-digit zero-padded 000000001 as 1" 'SPAWN_INTEGRATE_DRAIN_SECS=000000001\n'
r8_expect_ok "validator passes when the key is absent everywhere" 'OTHER=1\n'
r8_expect_ok "validator passes with an absent file key and valid capture" 'OTHER=1\n' set 7200
r8_expect_ok "validator passes with valid file and valid capture" 'SPAWN_INTEGRATE_DRAIN_SECS=7200\n' set 7200

if [ "$r8_fail" -ne 0 ]; then
  echo "r8-selftest: FAILURES above"
  exit 1
fi
echo "r8-selftest: all 32 helper behavioral cases passed"
R8SELF
check "R8 behavioral: trim_ends + read_env found-flag + persisted validator selftest (32 cases)" \
  bash "$r5_tmpd/r8-selftest.sh" "$r5_tmpd/r8-helpers.fn" "$r5_tmpd/r8-work"
echo "== R8 static pins done =="

# ===========================================================================
# R9 static + behavioral contract (Codex CR R8: blocking P1 + 3 P2)
#   R9-1 check_env_file runs at the pre-hold gate inside hold_landings,
#        ordered after hold_cas_or_die and BEFORE the persisted validator;
#   R9-2 a no-caller-override mid-build valid edit refreshes
#        SPAWN_INTEGRATE_DRAIN_SECS via the 4th-found-flag reader;
#   R9-3 stop_integrator's short-bound warning compares the startup
#        persisted capture (octal-safe normalized), never the invocation
#        override; the caller/default fallback is preserved;
#   R9-4 systemd/README.md documents the dual gates and the new truth.
# ===========================================================================
echo "== R9 static pins: pre-hold env gate, mid-build refresh, startup-truth drain =="
r9_deploy="$R7_DEPLOY"
r9_readme="$R7_README"
r5_func_body hold_landings "$r5_tmpd/r9-hold.fn"
r5_func_body stop_integrator "$r5_tmpd/r9-stop.fn"
cat "$r5_tmpd/r8-trim.fn" "$r5_tmpd/r9-stop.fn" >"$r5_tmpd/r9-stop-helpers.fn"

# --- R9-1: dual check_env_file gates and exact call ordering ---------------
r9_env_calls=$(grep -cF 'check_env_file "$live/spawn.env"' "$r9_deploy" || true)
check "R9-1 pin: deploy.sh has exactly two check_env_file spawn.env call sites (startup + hold_landings), got $r9_env_calls" \
  [ "$r9_env_calls" -eq 2 ]
check "R9-1 pin: hold_landings body calls check_env_file on \$live/spawn.env" \
  grep -qF 'check_env_file "$live/spawn.env"' "$r5_tmpd/r9-hold.fn"
r9_h_cas=$(grep -nF 'hold_cas_or_die' "$r5_tmpd/r9-hold.fn" | head -1 | cut -d: -f1 || true)
r9_h_env=$(grep -nF 'check_env_file "$live/spawn.env"' "$r5_tmpd/r9-hold.fn" | head -1 | cut -d: -f1 || true)
r9_h_val=$(grep -nE '^[[:space:]]*validate_persisted_integrate_drain_secs$' "$r5_tmpd/r9-hold.fn" | head -1 | cut -d: -f1 || true)
r9_h_guard=$(grep -nF '[ -z "${integrate_drain_env-}" ]' "$r5_tmpd/r9-hold.fn" | head -1 | cut -d: -f1 || true)
r9_h_reader=$(grep -nF 'read_env_var_from_file "$live/spawn.env" SPAWN_INTEGRATE_DRAIN_SECS fresh_drain fresh_drain_found' "$r5_tmpd/r9-hold.fn" | head -1 | cut -d: -f1 || true)
check "R9-1/R9-2 pin: ordering hold_cas_or_die < check_env_file < validator < refresh guard < reader (lines $r9_h_cas/$r9_h_env/$r9_h_val/$r9_h_guard/$r9_h_reader)" \
  bash -c 'a=$1; b=$2; c=$3; d=$4; e=$5; [ -n "$a$b$c$d$e" ] && [ "$a" -lt "$b" ] && [ "$b" -lt "$c" ] && [ "$c" -lt "$d" ] && [ "$d" -lt "$e" ]' _ \
  "$r9_h_cas" "$r9_h_env" "$r9_h_val" "$r9_h_guard" "$r9_h_reader"
check "R9-1 pin: the pre-hold gate refusal names the fail-closed hold contract via check_env_file" \
  grep -qF 'Nothing was done, and an owner' "$r9_deploy"

# --- R9-2: mid-build refresh guarded by the absent caller override ---------
check "R9-2 pin: hold_landings declares the fresh value + found flag locals" \
  grep -qF 'local fresh_drain="" fresh_drain_found=0' "$r5_tmpd/r9-hold.fn"
check "R9-2 pin: refresh is guarded by an empty integrate_drain_env (caller override wins)" \
  grep -qF 'if [ -z "${integrate_drain_env-}" ]; then' "$r5_tmpd/r9-hold.fn"
check "R9-2 pin: refresh uses the 4th found-flag reader on the live env file" \
  grep -qF 'read_env_var_from_file "$live/spawn.env" SPAWN_INTEGRATE_DRAIN_SECS fresh_drain fresh_drain_found' "$r5_tmpd/r9-hold.fn"
check "R9-2 pin: found key exports the fresh value" \
  grep -qF 'if [ "$fresh_drain_found" -eq 1 ]; then' "$r5_tmpd/r9-hold.fn"
check "R9-2 pin: found key exports SPAWN_INTEGRATE_DRAIN_SECS from the fresh_drain out-param" \
  grep -qF 'export SPAWN_INTEGRATE_DRAIN_SECS="$fresh_drain"' "$r5_tmpd/r9-hold.fn"
check "R9-2 pin: removed mid-build key unsets the variable (default path)" \
  bash -c 'awk "/if \[ -z \"\\\${integrate_drain_env-}\" \]; then/{f=1} f&&/unset SPAWN_INTEGRATE_DRAIN_SECS/{print; exit}" "$1" | grep -qF "unset SPAWN_INTEGRATE_DRAIN_SECS"' _ "$r5_tmpd/r9-hold.fn"

# --- R9-3: stop_integrator prefers the startup persisted capture -----------
check "R9-3 pin: stop_integrator local line no longer initializes own from the invocation env" \
  grep -qF 'local code=0 own="" own_trimmed="" short="" current_pid' "$r5_tmpd/r9-stop.fn"
check "R9-3 pin: the old inline own initializer is gone from stop_integrator" \
  bash -c '! grep -qF "local code=0 own=\${SPAWN_INTEGRATE_DRAIN_SECS:-7200}" "$1"' _ "$r5_tmpd/r9-stop.fn"
check "R9-3 pin: persisted capture is preferred when the startup globals are set" \
  grep -qF 'if [ "${persisted_integrate_drain_set-}" = set ]; then' "$r5_tmpd/r9-stop.fn"
check "R9-3 pin: persisted value is end-trimmed via trim_ends into own_trimmed" \
  grep -qF 'trim_ends "${persisted_integrate_drain_val-}" own_trimmed' "$r5_tmpd/r9-stop.fn"
check "R9-3 pin: trimmed persisted value must be base-10 digits" \
  grep -qF 'if [[ "$own_trimmed" =~ ^[0-9]+$ ]]; then' "$r5_tmpd/r9-stop.fn"
check "R9-3 pin: leading zeros are stripped octal-safely" \
  grep -qF 'own=${own_trimmed#"${own_trimmed%%[!0]*}"}' "$r5_tmpd/r9-stop.fn"
check "R9-3 pin: all-zero normalized value becomes 0" \
  grep -qF '[ -n "$own" ] || own=0' "$r5_tmpd/r9-stop.fn"
check "R9-3 pin: non-numeric persisted value keeps the raw trimmed text for the warning arm" \
  grep -qF 'own=$own_trimmed' "$r5_tmpd/r9-stop.fn"
check "R10-2 pin: the old env-read fallback own=\${SPAWN_INTEGRATE_DRAIN_SECS:-7200} is gone from stop_integrator" \
  bash -c '! grep -qF "own=\${SPAWN_INTEGRATE_DRAIN_SECS:-7200}" "$1"' _ "$r5_tmpd/r9-stop.fn"
check "R10-2 pin: persisted-unset branch keys on the startup caller marker integrate_drain_env" \
  grep -qF 'elif [ -n "${integrate_drain_env-}" ]; then' "$r5_tmpd/r9-stop.fn"
check "R10-2 pin: caller-marker branch derives own from the captured integrate_drain_env_val" \
  grep -qF 'own=${integrate_drain_env_val:-7200}' "$r5_tmpd/r9-stop.fn"
check "R10-2 pin: no-persisted/no-caller branch hard-defaults own=7200 (startup truth)" \
  grep -qxF '    own=7200' "$r5_tmpd/r9-stop.fn"
check "R9-3 pin: below-deploy warning still names the derived own bound and deploy bound" \
  grep -qF "is below the deploy's (\$drain_secs s)" "$r5_tmpd/r9-stop.fn"
check "R9-3 pin: false all-verdicts phrase stays gated on an empty short" \
  bash -c 'grep -qF "drained: every gate that was running recorded its verdict" "$1" && grep -qF "if [ -z \"\$short\" ]; then" "$1"' _ "$r5_tmpd/r9-stop.fn"

# --- R9-4: README contract wording -----------------------------------------
check "R9-4 pin: README has the Round 9 dual-gate section" \
  grep -qF 'Round 9: the second `check_env_file` gate, mid-build refresh and' "$r9_readme"
check "R9-4 pin: README states the second gate runs inside hold_landings" \
  grep -qF 'runs a second time inside `hold_landings`' "$r9_readme"
check "R9-4 pin: README states LF-only parity requirement" \
  grep -qF 'file must be LF-only shell/systemd parity syntax' "$r9_readme"
check "R9-4 pin: README names the backslash-continued comment poison" \
  grep -qF 'backslash-continued `#` comment' "$r9_readme"
check "R9-4 pin: README promises zero holds/zero stops on refusal" \
  grep -qF 'zero holds taken and zero stops' "$r9_readme"
check "R9-4 pin: README documents POSIX [[:space:]] end-trim" \
  grep -qF 'trailing POSIX `[[:space:]]`' "$r9_readme"
check "R9-4 pin: README explicitly denies CRLF tolerance for spawn.env" \
  grep -qF "the reader's line-end CR removal must not be read as CRLF" "$r9_readme"
check "R9-4 pin: README documents the no-override mid-build refresh" \
  grep -qF 'is refreshed into the hold/units sizing inside' "$r9_readme"
check "R9-4 pin: README keeps the 7200->86000 refresh to the 86660 cap tooth" \
  grep -qF 'refreshes the units sizing to eff 86060 / need 86660' "$r9_readme"
check "R9-4 pin: README states the refresh is skipped with a caller override" \
  grep -qF 'refresh block is skipped whenever' "$r9_readme"
check "R9-4 pin: README names the startup persisted globals as the diagnostic truth" \
  grep -qF 'persisted_integrate_drain_set/val' "$r9_readme"
check "R9-4 pin: README states the diagnostic is immune to the invocation override" \
  grep -qF 'it is immune to' "$r9_readme"
check "R9-4 pin: README documents the persisted-1/caller-86000 warning scenario" \
  grep -qF 'A persisted `1` alongside a caller `86000`' "$r9_readme"

# --- R9-3 behavioral teeth: run the REAL extracted stop_integrator body ---
cat > "$r5_tmpd/r9-selftest.sh" <<'R9SELF'
#!/bin/bash
# R9-3 derivation teeth against the extracted deploy.sh function (trim_ends
# + stop_integrator). All side effects are stubbed; only the R9-3 bound
# derivation and the warning/verdict branching are under test.
set -u
work=${1:?usage: r9-selftest.sh <workdir> <helpers.fn>}
helpers=${2:?}
mkdir -p "$work/live/bin"
cat >"$work/live/bin/spawn" <<'SPAWN'
#!/bin/bash
exit 0
SPAWN
chmod +x "$work/live/bin/spawn"
# shellcheck disable=SC1090
. "$helpers"

r9f_fail=0
r9f_ok() { printf 'r9-selftest ok: %s\n' "$1"; }
r9f_bad() { printf 'r9-selftest FAIL: %s\n' "$1"; r9f_fail=$((r9f_fail + 1)); }

say() { printf 'SAY|%s\n' "$*"; }
die() { printf 'DIE|%s\n' "$*" >&2; exit 42; }
stop_unit_now() { printf 'STOP_UNIT_NOW\n'; }
drain_supported() { return 0; }
units_mode_pid() { return 1; }
systemctl() { return 0; }
# Neutral drain runner: strip timeout options/seconds and exec the real
# (fake) spawn so the pipeline ends rc0.
timeout() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --kill-after=*) shift ;;
      -*) shift ;;
      [0-9]*) shift ;;
      *) break ;;
    esac
  done
  exec "$@"
}

run_case() { # <name> <pset:set|unset> <pval> <caller|-> <want-fixed> <unwant-fixed|-> [drain-secs]
  local name=$1 pset=$2 pval=$3 caller=$4 want=$5 unwant=$6 drain_override=${7-} out rc=0
  live="$work/live" drain_secs="${drain_override:-3600}" deploy_stop_mode=drain deploy_stop_units_pid=""
  if [ "$pset" = set ]; then
    persisted_integrate_drain_set=set
    persisted_integrate_drain_val="$pval"
  else
    unset persisted_integrate_drain_set persisted_integrate_drain_val
  fi
  # R10-2: the persisted-unset branch reads the STARTUP caller capture
  # markers (integrate_drain_env=set / integrate_drain_env_val), exactly as
  # deploy.sh records them around the startup source/restore block; it must
  # not read a value a mid-build refresh exported into the live shell.
  if [ "$caller" = - ]; then
    unset SPAWN_INTEGRATE_DRAIN_SECS integrate_drain_env_val
    integrate_drain_env=""
  else
    export SPAWN_INTEGRATE_DRAIN_SECS="$caller"
    integrate_drain_env=set
    integrate_drain_env_val="$caller"
  fi
  out=$(stop_integrator 2>&1) || rc=$?
  if [ "$rc" -ne 0 ]; then
    r9f_bad "$name: stop_integrator rc=$rc out=$(printf '%s' "$out" | tr '\n' '|' | head -c 500)"
    return
  fi
  if ! printf '%s' "$out" | grep -qF "$want"; then
    r9f_bad "$name: missing want [$want] out=$(printf '%s' "$out" | tr '\n' '|' | head -c 700)"
    return
  fi
  if [ "$unwant" != - ] && printf '%s' "$out" | grep -qF "$unwant"; then
    r9f_bad "$name: found forbidden [$unwant] out=$(printf '%s' "$out" | tr '\n' '|' | head -c 700)"
    return
  fi
  r9f_ok "$name"
}

# The Codex R8 P1 scenario: persisted 1s, caller override 86000. The running
# integrator started with 1s, so the below-deploy warning must name 1s and
# the false all-verdicts success line must NOT appear.
run_case "R9-3 persisted=1 + caller=86000 warns with the persisted 1s bound" \
  set 1 86000 \
  "SPAWN_INTEGRATE_DRAIN_SECS, 1 s) is below the deploy's (3600 s)" \
  "drained: every gate that was running recorded its verdict"
# Regression A: no persisted key + caller 60. run_case explicitly sets the
# R10-2 startup capture markers integrate_drain_env=set and
# integrate_drain_env_val=60 (the invocation capture), so the fixed
# persisted-unset branch derives own=60 and the below-deploy warning fires.
run_case "R9-3/R10-2 regression: persisted unset + caller=60 markers warn with 60s" \
  unset "" 60 \
  "SPAWN_INTEGRATE_DRAIN_SECS, 60 s) is below the deploy's (3600 s)" \
  "drained: every gate that was running recorded its verdict"
# Regression B derivation: persisted zero-padded 070000 normalizes to 70000
# (octal-safe), which is above the 3600s deploy bound -> no warning and the
# truthful all-verdicts phrase.
run_case "R9-3 persisted=070000 normalizes to 70000 and claims the verdict drain" \
  set 070000 - \
  "drained: every gate that was running recorded its verdict" \
  "is below the deploy's"
# Non-numeric persisted text reaches the dedicated "not a bound the running
# integrator started with" warning arm instead of arithmetic failure.
run_case "R9-3 non-numeric persisted value hits the own-bound warning arm" \
  set bogus - \
  "is 'bogus', not a bound the running integrator started with" \
  "drained: every gate that was running recorded its verdict"

# R10-2 Case 5 (Codex CR R9 P2-1): persisted key absent at startup AND no
# caller override (integrate_drain_env is set-but-empty), while the R9-2
# mid-build refresh has exported SPAWN_INTEGRATE_DRAIN_SECS=86000 in this
# shell. The fixed fallback must ignore that refreshed variable, derive
# own=7200 (the integrator's compiled default), compare against the deploy's
# drain_secs=8000, warn the exact 7200-vs-8000 mismatch, and withhold the
# false all-verdicts phrase.
r10c5_out="" r10c5_rc=0
live="$work/live" drain_secs=8000 deploy_stop_mode=drain deploy_stop_units_pid=""
unset persisted_integrate_drain_set persisted_integrate_drain_val
integrate_drain_env=""
unset integrate_drain_env_val
export SPAWN_INTEGRATE_DRAIN_SECS=86000
r10c5_out=$(stop_integrator 2>&1) || r10c5_rc=$?
if [ "$r10c5_rc" -ne 0 ]; then
  r9f_bad "R10-2 Case5: stop_integrator rc=$r10c5_rc out=$(printf '%s' "$r10c5_out" | tr '\n' '|' | head -c 500)"
elif ! printf '%s' "$r10c5_out" | grep -qF "SPAWN_INTEGRATE_DRAIN_SECS, 7200 s) is below the deploy's (8000 s)"; then
  r9f_bad "R10-2 Case5: missing 7200-vs-8000 warning out=$(printf '%s' "$r10c5_out" | tr '\n' '|' | head -c 700)"
elif printf '%s' "$r10c5_out" | grep -qF "drained: every gate that was running recorded its verdict"; then
  r9f_bad "R10-2 Case5: false all-verdicts phrase present out=$(printf '%s' "$r10c5_out" | tr '\n' '|' | head -c 700)"
else
  r9f_ok "R10-2 Case5: mid-build 86000 ignored; own=7200 warns below deploy 8000; no false verdict"
fi

if [ "$r9f_fail" -ne 0 ]; then
  echo "r9-selftest: FAILURES above ($r9f_fail)"
  exit 1
fi
echo "r9-selftest: all 5 R9/R10 stop_integrator derivation cases passed (4 R9 + R10-2 Case5)"
R9SELF
check "R9 behavioral: extracted stop_integrator R9-3/R10-2 derivation teeth (5 cases)" \
  bash "$r5_tmpd/r9-selftest.sh" "$r5_tmpd/r9-work" "$r5_tmpd/r9-stop-helpers.fn"

echo "== R9 static pins done =="

# ===========================================================================
# R10 static + behavioral contract (Codex CR R9: single blocking P1 + 2 P2)
#   R10-1 spawn.env is sourced exactly once at startup behind
#        spawn_env_loaded; run_with_spawn_env funnels ALL post-startup spawn
#        calls (list / release / record / 3 holds / main landing) and never
#        re-sources a mid-build rewrite; the hold TTL uses the pure reader;
#   R10-2 stop_integrator's persisted-unset branch uses the startup caller
#        capture integrate_drain_env/val or the hard 7200 default, never the
#        mid-build-refreshed shell variable (the R9 selftest Case 5 tooth);
#   R10-3 README documents the deleted-assignment unset path and the funnel.
# ===========================================================================
echo "== R10 static pins: startup-loaded env funnel + startup-truth drain =="
r10_deploy="$R7_DEPLOY"
r10_readme="$R7_README"
r10_test_self=${BASH_SOURCE[0]}
r5_func_body run_with_spawn_env "$r5_tmpd/r10-run-env.fn"
r5_func_body load_checked_env_file "$r5_tmpd/r11-load-env.fn"
r5_func_body checked_env_python "$r5_tmpd/r12-check-env-python.fn"
r5_func_body check_env_file "$r5_tmpd/r10-check-env.fn"
r5_func_body mission_holds_json "$r5_tmpd/r10-holds-json.fn"
r5_func_body release_owned_hold "$r5_tmpd/r10-release-own.fn"
r5_func_body record_finished "$r5_tmpd/r10-record-finished.fn"
r5_func_body hold_landings "$r5_tmpd/r10-hold.fn"
r5_func_body stop_integrator "$r5_tmpd/r10-stop.fn"

# --- R11-1: latch lifecycle + the single-FD validated loader ---------------
r10_flag0=$(grep -nF 'spawn_env_loaded=0' "$r10_deploy" | head -1 | cut -d: -f1 || true)
r10_trap_line=$(grep -nF 'trap on_exit EXIT' "$r10_deploy" | head -1 | cut -d: -f1 || true)
r10_flag1=$(grep -nF 'spawn_env_loaded=1' "$r10_deploy" | head -1 | cut -d: -f1 || true)
r11_start_load=$(grep -nF 'if ! load_checked_env_file "$live/spawn.env"; then' "$r10_deploy" | head -1 | cut -d: -f1 || true)
check "R11-1 pin: spawn_env_loaded=0 is initialized before trap on_exit EXIT (lines $r10_flag0/$r10_trap_line)" \
  bash -c 'a=$1; b=$2; [ -n "$a$b" ] && [ "$a" -lt "$b" ]' _ "$r10_flag0" "$r10_trap_line"
check "R11-1 pin: spawn_env_loaded=1 is set right after the R11 startup loader (lines $r11_start_load/$r10_flag1)" \
  bash -c 'a=$1; b=$2; [ -n "$a$b" ] && [ "$a" -lt "$b" ]' _ "$r11_start_load" "$r10_flag1"
# R11 permanently removes dot-sourcing: ZERO literal `. "$live/spawn.env"` or
# `. "$env_file"` text anywhere in deploy.sh (code and comments alike).
r11_dot_live=$(grep -cF '. "$live/spawn.env"' "$r10_deploy" || true)
r11_dot_env=$(grep -cF '. "$env_file"' "$r10_deploy" || true)
check "R11-1 pin: ZERO dot-source of \"\$live/spawn.env\" anywhere in deploy.sh (got $r11_dot_live)" \
  [ "$r11_dot_live" -eq 0 ]
check "R11-1 pin: ZERO dot-source of \"\$env_file\" anywhere in deploy.sh (got $r11_dot_env)" \
  [ "$r11_dot_env" -eq 0 ]
r10_legacy_blocks=$(grep -cF 'set -a && . "$live/spawn.env"' "$r10_deploy" || true)
check "R11-1 pin: zero legacy one-line source blocks remain, got $r10_legacy_blocks" \
  [ "$r10_legacy_blocks" -eq 0 ]
check "R11-1 pin: load_checked_env_file is defined" \
  grep -qF 'load_checked_env_file() {' "$r10_deploy"
# R13 pattern variables: the PY heredoc line contains single quotes, so build
# the fixed string in a double-quoted var. The old R12 declare-glob pin is
# replaced by the exact attribute-field parse pins below.
r12_py_heredoc_pat="python3 -I - \"\$@\" <<'PY'"
r13_attr_arm_pat='-- | -x) ;;'
check "R12-1 pin: checked_env_python helper is defined" \
  grep -qF 'checked_env_python() {' "$r10_deploy"
check "R12-1 pin: helper runs python3 in isolated mode with a quoted PY heredoc" \
  grep -qF "$r12_py_heredoc_pat" "$r10_deploy"
check "R12-1 pin: helper opens the env file once O_RDONLY|O_NONBLOCK" \
  grep -qF 'os.open(path, os.O_RDONLY | os.O_NONBLOCK)' "$r5_tmpd/r12-check-env-python.fn"
check "R12-1 pin: helper verifies S_ISREG on the exact opened fd (P1-4 FIFO)" \
  grep -qF 'stat.S_ISREG(os.fstat(fd).st_mode)' "$r5_tmpd/r12-check-env-python.fn"
check "R12-1 pin: helper rejects >1MiB, NUL bytes and invalid UTF-8" \
  bash -c 'grep -qF "MAX_ENV_BYTES = 1024 * 1024" "$1" && grep -qF "b\"\x00\" in data" "$1" && grep -qF "UnicodeDecodeError" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R14-1 pin: engine policy is the positive SPAWN_ allowlist regex with the controller-pin exclusion (P1-1)" \
  grep -qF 'SPAWN_KEY_RE = re.compile(r"^SPAWN_[A-Z0-9_]+$")' "$r5_tmpd/r12-check-env-python.fn"
check "R14-1 pin: the deploy-private controller pin key is named and excluded" \
  bash -c 'grep -qF "SPAWN_CONTROLLER_PIN_KEY = \"SPAWN_CONTROLLER_PIN_PID\"" "$1" && grep -qF "if key == SPAWN_CONTROLLER_PIN_KEY:" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R14-1 pin: key_allowed is the single allowlist membership predicate" \
  grep -qF 'return bool(SPAWN_KEY_RE.match(key)) or key in ALLOWED_PG_KEYS' "$r5_tmpd/r12-check-env-python.fn"
check "R14-1 pin: exactly the four config.rs libpq_defaults PG keys are allowlisted" \
  grep -qF 'ALLOWED_PG_KEYS = frozenset(("PGPASSFILE", "PGPORT", "PGUSER", "PGDATABASE"))' "$r5_tmpd/r12-check-env-python.fn"
check "R14-1 pin: one shared resolve_deploy_pairs is called by BOTH --dump and --exec" \
  bash -c 'grep -qF "def resolve_deploy_pairs(pairs):" "$1" && [ "$(grep -cF "resolved = resolve_deploy_pairs(pairs)" "$1")" -eq 2 ]' _ "$r5_tmpd/r12-check-env-python.fn"
check "R14-5/R15-P1-2 pin: resolver fails closed when the winning DB source is blank or whitespace-only (R15 unified db_source gate)" \
  grep -qF 'if db_source is None or not db_source.strip():' "$r5_tmpd/r12-check-env-python.fn"
check "R14-1 pin: the old R13 uppercase-regex/five-proxy/denylist policy is gone from the engine" \
  bash -c '! grep -qF "UPPER_KEY_RE = re.compile" "$1" && ! grep -qF "def key_policy_ok(key):" "$1" && ! grep -qF "ftp_proxy" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R12-1 pin: --dump writes the NUL count/pairs/END stream" \
  bash -c 'grep -qF "def emit_dump" "$1" && grep -qF "END\\0" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R14-P2-2 pin: loader opens the dump producer on a DYNAMIC FD and captures its PID" \
  bash -c 'grep -qF "exec {_lce_fd}< <(checked_env_python --dump \"\$_lce_file\" 2>/dev/null)" "$1" && grep -qF "_lce_pid=\$!" "$1"' _ "$r10_deploy"
check "R14-P2-2 pin: loader reads the NUL count via the dynamic FD with a read-ok latch" \
  grep -qF "IFS= read -r -d '' _lce_count <&\"\$_lce_fd\" || _lce_read_ok=0" "$r10_deploy"
check "R12-1 pin: loader verifies the count regex" \
  grep -qF '[[ $_lce_count =~ ^[0-9]+$ ]]' "$r10_deploy"
check "R14-P2-2 pin: loader marks read failure and breaks on a truncated key token" \
  grep -qF 'IFS= read -r -d '"'"''"'"' _lce_k <&"$_lce_fd" || { _lce_read_ok=0; break; }' "$r10_deploy"
check "R14-P2-2 pin: loader marks read failure and breaks on a truncated value token" \
  grep -qF 'IFS= read -r -d '"'"''"'"' _lce_value <&"$_lce_fd" || { _lce_read_ok=0; break; }' "$r10_deploy"
check "R12-1 pin: loader requires the terminal END marker (zero-truncation)" \
  grep -qF '[ "$_lce_end" = "END" ] || _lce_read_ok=0' "$r10_deploy"
check "R14-P2-2 pin: loader closes the dynamic FD (no stderr redirect on the redirection-only exec) and WAITs for the producer rc" \
  bash -c 'grep -qF "exec {_lce_fd}>&- || true" "$1" && grep -qF "wait \"\$_lce_pid\" 2>/dev/null || _lce_rc=\$?" "$1" && grep -qF "if [ \"\$_lce_read_ok\" -ne 1 ] || [ \"\$_lce_rc\" -ne 0 ]; then" "$1"' _ "$r10_deploy"
check "R14-P2-2/P1-3 pin: neither dynamic-FD close may carry 2>/dev/null on the exec (that would permanently silence the shell stderr)" \
  bash -c '! grep -qF "exec {_lce_fd}>&- 2>/dev/null" "$1" && ! grep -qF "exec {_rev_fd}>&- 2>/dev/null" "$1" && grep -qF "exec {_rev_fd}>&- || true" "$1"' _ "$r10_deploy"
check "R14-1 pin: bash pre-flight keeps the _lce_* loop-index guard and the controller-pin refusal" \
  bash -c 'grep -qF "case \$_lce_k in _lce_*) return 1 ;; esac" "$1" && grep -qF "if [ \"\$_lce_k\" = \"SPAWN_CONTROLLER_PIN_PID\" ]; then return 1; fi" "$1"' _ "$r5_tmpd/r11-load-env.fn"
check "R14-1 pin: bash pre-flight re-checks the exact SPAWN_ allowlist regex before any export" \
  grep -qF '[[ ! $_lce_k =~ ^SPAWN_[A-Z0-9_]+$ ]] &&' "$r5_tmpd/r11-load-env.fn"
check "R14-1 pin: bash pre-flight admits exactly the four PG keys in its regex arm" \
  grep -qF '[[ ! $_lce_k =~ ^(PGPASSFILE|PGPORT|PGUSER|PGDATABASE)$ ]]' "$r5_tmpd/r11-load-env.fn"
check "R14-1 pin: the old R13 protected-name denylist case arm is gone from the loader" \
  bash -c '! grep -qF "release_owner_gate_hold|IFS|BASH_ENV|ENV) return 1" "$1"' _ "$r5_tmpd/r11-load-env.fn"
check "R13-1 pin: bash pre-flight parses the declare -p attribute field and accepts only --/-x (P1-1)" \
  bash -c 'grep -qF "_lce_decl=\$(declare -p \"\$_lce_k\" 2>/dev/null) || _lce_decl=\"\"" "$1" && grep -qF "if [ -n \"\$_lce_decl\" ]; then" "$1" && grep -qF "_lce_attrs=\${_lce_decl#declare }" "$1" && grep -qF "_lce_attrs=\${_lce_attrs%% *}" "$1" && grep -qF -- "$2" "$1"' _ "$r5_tmpd/r11-load-env.fn" "$r13_attr_arm_pat"
check "R11-1 pin: loader applies parsed pairs only via export --" \
  grep -qF 'export -- "${_lce_names[_lce_i]}=${_lce_values[_lce_i]}"' "$r10_deploy"
check "R11-1 pin: extracted loader body contains no dot-source or eval" \
  bash -c '! grep -nE "(^|[[:space:]])(\.|eval)([[:space:]]|$)" "$1"' _ "$r5_tmpd/r11-load-env.fn"
check "R11-1 pin: run_with_spawn_env is defined with the mandated body" \
  grep -qF 'run_with_spawn_env() {' "$r10_deploy"
check "R11-1 pin: helper fast path keys on the spawn_env_loaded latch" \
  grep -qF 'if [ "${spawn_env_loaded-0}" = 1 ]; then' "$r5_tmpd/r10-run-env.fn"
check "R12-1 pin: helper latch-0 path execs checked_env_python --exec with the file and --" \
  grep -qF 'checked_env_python --exec "$live/spawn.env" -- "$@"' "$r5_tmpd/r10-run-env.fn"
check "R12-1 pin: extracted run helper no longer calls the bash loader/subshell" \
  bash -c '! grep -qF "load_checked_env_file" "$1"' _ "$r5_tmpd/r10-run-env.fn"
check "R11-1 pin: helper early path no longer calls check_env_file or dot-sources" \
  bash -c '! grep -qF "check_env_file" "$1" && ! grep -qF ". \"$env_file\"" "$1"' _ "$r5_tmpd/r10-run-env.fn"
check "R14-P1-6 pin: --exec scrubs EVERY inherited PG* name plus the three DB/cred names (P1-6)" \
  bash -c 'grep -qF "SCRUB_DB_KEYS = (" "$1" && grep -qF "\"SPAWN_DATABASE_URL\", \"DATABASE_URL\", \"CREDENTIALS_DIRECTORY\"," "$1" && grep -qF "if key.startswith(\"PG\") or key in SCRUB_DB_KEYS:" "$1" && grep -qF "env.pop(key, None)" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R14-P1-4 pin: CREDENTIALS_DIRECTORY is read as the resolution input but never matches key_allowed (so it is never emitted/applied)" \
  bash -c 'grep -qF "if key == \"CREDENTIALS_DIRECTORY\":" "$1" && grep -qF "cred_status, secret = load_credential_secret(cred_dir)" "$1" && grep -qF "if not key_allowed(key):" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R13-1/R14-P2-1 pin: Rust-parity load_credential_secret mirrors config.rs (O_NOFOLLOW/mode0077/64KiB/UTF-8) and nests the CR strip exactly like config.rs:71-75" \
  bash -c 'grep -qF "def load_credential_secret(cred_dir):" "$1" && grep -qF "getattr(os, \"O_NOFOLLOW\", 0)" "$1" && grep -qF "(cst.st_mode & 0o077) != 0" "$1" && grep -qF "0 < size <= CREDENTIAL_MAX_BYTES" "$1" && grep -qF "CREDENTIAL_NAME = \"spawn.database-url\"" "$1" && grep -qF "if secret.endswith(\"\\n\"):" "$1" && grep -qF "if secret.endswith(\"\\r\"):" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R12-1 pin: --exec replaces the process image via os.execvpe, OSError -> 127" \
  grep -qF 'os.execvpe(cmd[0], cmd, env)' "$r5_tmpd/r12-check-env-python.fn"
check "R14-P1-6 pin: startup scrub loop covers the drain key, the three DB/cred names and EVERY inherited PG* via prefix expansion" \
  grep -qF 'for _scrub_k in SPAWN_INTEGRATE_DRAIN_SECS SPAWN_DATABASE_URL DATABASE_URL CREDENTIALS_DIRECTORY "${!PG@}"; do' "$r10_deploy"
check "R14-P1-6 pin: a scrub target that cannot be unset latches spawn_env_failed and dies fail-closed" \
  bash -c 'grep -qF "if ! unset \"\$_scrub_k\" 2>/dev/null; then" "$1" && grep -qF "    spawn_env_failed=1" "$1" && grep -qF "die \"could not scrub inherited variable \$_scrub_k before loading \$live/spawn.env\"" "$1" && grep -qF "unset _scrub_k" "$1"' _ "$r10_deploy"
check "R14-P1-6 pin: the scrub block is fenced by extraction markers for the R14 selftest" \
  bash -c 'grep -qF "# R14-P1-6-SCRUB-BEGIN (extracted verbatim by deploy/test-deploy.sh R14)" "$1" && grep -qF "# R14-P1-6-SCRUB-END" "$1"' _ "$r10_deploy"
check "R14-P1-6 pin: the old single ten-name unset line is gone" \
  bash -c '! grep -qF "unset SPAWN_INTEGRATE_DRAIN_SECS SPAWN_DATABASE_URL DATABASE_URL CREDENTIALS_DIRECTORY PGHOST PGPORT PGUSER PGDATABASE PGPASSWORD PGPASSFILE" "$1"' _ "$r10_deploy"
check "R13-1 pin: spawn_env_failed=0 is initialized beside spawn_env_loaded=0 before trap on_exit EXIT (P1-4)" \
  bash -c 'a=$(grep -nF "spawn_env_loaded=0" "$1" | head -1 | cut -d: -f1); b=$(grep -nF "spawn_env_failed=0" "$1" | head -1 | cut -d: -f1); c=$(grep -nF "trap on_exit EXIT" "$1" | head -1 | cut -d: -f1); [ -n "$a$b$c" ] && [ "$a" -lt "$c" ] && [ "$b" -lt "$c" ]' _ "$r10_deploy"
check "R13-1 pin: verdict_file is made readonly right after the positional existence die (P1-2)" \
  grep -qF 'readonly verdict_file' "$r10_deploy"
check "R13-1 pin: startup load failure sets spawn_env_failed=1 and dies with the mandated message (P1-4)" \
  bash -c 'grep -qF "if ! load_checked_env_file \"\$live/spawn.env\"; then" "$1" && grep -qF "  spawn_env_failed=1" "$1" && grep -qF "die \"could not load validated \$live/spawn.env\"" "$1"' _ "$r10_deploy"
check "R13-1 pin: run_with_spawn_env failed-latch branch returns 1 before any child (P1-4)" \
  grep -qF 'elif [ "${spawn_env_failed-0}" = 1 ]; then' "$r5_tmpd/r10-run-env.fn"
check "R13-1 pin: checked_env_python is defined above read_env_var_from_file so all four helpers share one engine" \
  bash -c 'a=$(grep -nF "checked_env_python() {" "$1" | head -1 | cut -d: -f1); b=$(grep -nF "read_env_var_from_file() {" "$1" | head -1 | cut -d: -f1); [ -n "$a$b" ] && [ "$a" -lt "$b" ]' _ "$r10_deploy"
check "R14-P1-3 pin: reader opens the --get producer on a dynamic FD and captures its PID" \
  bash -c 'grep -qF "exec {_rev_fd}< <(checked_env_python --get \"\$file\" \"\$key\" 2>/dev/null)" "$1" && grep -qF "_rev_pid=\$!" "$1"' _ "$r5_tmpd/r8-read.fn"
check "R14-P1-3 pin: reader reads the three NUL tokens into state/value/end vars" \
  bash -c 'grep -qF "IFS= read -r -d '"'"''"'"' _rev_state <&\"\$_rev_fd\" || _rev_state=\"\"" "$1" && grep -qF "IFS= read -r -d '"'"''"'"' _rev_value <&\"\$_rev_fd\" || _rev_value=\"\"" "$1" && grep -qF "IFS= read -r -d '"'"''"'"' _rev_end <&\"\$_rev_fd\" || _rev_end=\"\"" "$1"' _ "$r5_tmpd/r8-read.fn"
check "R14-P1-3 pin: reader waits for the producer and maps found/absent rc0, missing rc3, else rc1" \
  bash -c 'grep -qF "wait \"\$_rev_pid\" 2>/dev/null || _rev_rc=\$?" "$1" && grep -qF "[ \"\$_rev_state\" = \"found\" ] && [ \"\$_rev_end\" = \"END\" ] && [ \"\$_rev_rc\" -eq 0 ]" "$1" && grep -qF "[ \"\$_rev_state\" = \"missing\" ] && [ \"\$_rev_end\" = \"END\" ] && [ \"\$_rev_rc\" -eq 3 ]" "$1" && grep -qF "return 3" "$1" && grep -qF "return 1" "$1"' _ "$r5_tmpd/r8-read.fn"
check "R14-P1-2 pin: check_env_file captures BOTH the validator message and exit status with a fallback naming the rc" \
  bash -c 'grep -qF "err=\$(checked_env_python --check \"\$file\" 2>/dev/null) || rc=\$?" "$1" && grep -qF "if [ \"\$rc\" -ne 0 ] || [ -n \"\$err\" ]; then" "$1" && grep -qF "die \"\${err:-could not validate \$file (validator exited \$rc)}. \$hold\"" "$1"' _ "$r5_tmpd/r10-check-env.fn"
check "R14-P1-7 pin: deploy_with_db routes every DB client through the --db-exec engine mode" \
  bash -c 'grep -qF "deploy_with_db() {" "$1" && grep -qF "checked_env_python --db-exec -- \"\$@\"" "$1"' _ "$r10_deploy"
check "R14-P1-7 pin: the two deploy.sh DB sites now call deploy_with_db WITHOUT a URL argument" \
  bash -c 'grep -qF "rows=\$(deploy_with_db env PGOPTIONS='"'"'-c default_transaction_read_only=on'"'"' \\" "$1" && grep -qF "deploy_with_db pg_dump -Fc -f \"\$dump\"" "$1" && ! grep -qF "with_db \"\$SPAWN_DATABASE_URL\"" "$1"' _ "$r10_deploy"
check "R14-P1-7/R15-P1-3 pin: mode_db_exec takes the URL only from SPAWN_DATABASE_URL and forces -w -d with a raw-bytes PGPASSWORD via os.environb" \
  bash -c 'grep -qF "url = os.environ.get(\"SPAWN_DATABASE_URL\", \"\")" "$1" && grep -qF "envb = dict(os.environb)" "$1" && grep -qF "envb[b\"PGCONNECT_TIMEOUT\"] = b\"10\"" "$1" && grep -qF "envb[b\"PGPASSWORD\"] = pg_pass" "$1" && grep -qF "envb.pop(b\"PGPASSWORD\", None)" "$1" && grep -qF "os.execvpe(cmd[0], cmd + [\"-w\", \"-d\", clean_url], envb)" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R14-P1-7/R15-P1-3/R16-P1-2 pin: URI parser cuts authority only on / and ? (no # fragment split), recovers POSIX bytes via os.fsencode before unquote_to_bytes and never calls unquote_plus" \
  bash -c 'grep -qF "def parse_db_uri(url):" "$1" && grep -qF "urllib.parse.unquote_to_bytes(os.fsencode(raw))" "$1" && grep -qF "urllib.parse.unquote_to_bytes(os.fsencode(k_raw))" "$1" && ! grep -qF "urllib.parse.unquote(raw)" "$1" && ! grep -qF "urllib.parse.unquote_plus" "$1" && grep -qF "if ch == \"/\" or ch == \"?\":" "$1" && grep -qF "def parse_db_conninfo(text):" "$1" && grep -qF "os.fsencode(pg_pass)" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"

# --- R10-1: every post-startup site funnels through the helper -------------
check "R10-1 pin: mission_holds_json calls run_with_spawn_env mission list" \
  grep -qF 'run_with_spawn_env "$bin" mission list 2>/dev/null' "$r5_tmpd/r10-holds-json.fn"
check "R10-1 pin: release_owned_hold calls run_with_spawn_env mission release --expect-hold" \
  grep -qF 'run_with_spawn_env "$hbin" mission release --source "$missions" --expect-hold "$target" 2>&1' "$r5_tmpd/r10-release-own.fn"
check "R10-1 pin: record_finished calls run_with_spawn_env mission deployed" \
  grep -qF 'run_with_spawn_env "$live/bin/spawn" mission deployed --head "$commit" --ok "$ok"' "$r5_tmpd/r10-record-finished.fn"
r10_hold_helper_calls=$(grep -cF 'run_with_spawn_env env SPAWN_SOURCE_HOLD_SECS="$hold_ttl"' "$r5_tmpd/r10-hold.fn" || true)
check "R10-1 pin: hold_landings routes all 3 hold create/renew calls through the helper (got $r10_hold_helper_calls)" \
  [ "$r10_hold_helper_calls" -eq 3 ]
check "R10-1 pin: hold_landings reads SPAWN_SOURCE_HOLD_SECS via the pure reader" \
  grep -qF 'read_env_var_from_file "$live/spawn.env" SPAWN_SOURCE_HOLD_SECS configured_hold_secs' "$r5_tmpd/r10-hold.fn"
check "R10-1 pin: the main --main landing read funnels through the helper" \
  grep -qF 'main_landing=$(run_with_spawn_env "$live/bin/spawn" mission landing --source "$missions")' "$r10_deploy"
check "R10-1 pin: the old main_landing raw source block is gone" \
  bash -c '! grep -qF "main_landing=\$(set -a && . \"\$live/spawn.env\"" "$1"' _ "$r10_deploy"
for r10_pair in "mission_holds_json:$r5_tmpd/r10-holds-json.fn" \
                 "release_owned_hold:$r5_tmpd/r10-release-own.fn" \
                 "record_finished:$r5_tmpd/r10-record-finished.fn" \
                 "hold_landings:$r5_tmpd/r10-hold.fn"; do
  r10_fn_name=${r10_pair%%:*}
  r10_fn_file=${r10_pair#*:}
  check "R10-1 pin: $r10_fn_name body contains zero raw . \"\$live/spawn.env\" sources" \
    bash -c '! grep -qF ". \"\$live/spawn.env\"" "$1"' _ "$r10_fn_file"
done
check "R10-2 pin (R10 section): stop_integrator R10-2 branch markers present in the extracted body" \
  bash -c 'grep -qF "elif [ -n \"\${integrate_drain_env-}\" ]; then" "$1" && grep -qF "own=\${integrate_drain_env_val:-7200}" "$1" && grep -qxF "    own=7200" "$1"' _ "$r5_tmpd/r10-stop.fn"

# --- R10-3: README contract wording ----------------------------------------
check "R10-3 pin: README has the Round 10 startup-env funnel section" \
  grep -qF 'Round 10: the startup-validated environment funnel' "$r10_readme"
check "R10-3 pin: README fixes the deleted spawn.env file / garbled line wording" \
  grep -qF 'deleted spawn.env file or garbled line' "$r10_readme"
check "R10-3 pin: README documents deleting only the DRAIN assignment line as the unset path" \
  grep -qF 'deleting only the `SPAWN_INTEGRATE_DRAIN_SECS` assignment line' "$r10_readme"
check "R10-3 pin: README names the spawn_env_loaded latch and run_with_spawn_env helper" \
  bash -c 'grep -qF "spawn_env_loaded=1" "$1" && grep -qF "run_with_spawn_env" "$1"' _ "$r10_readme"
check "R10-3 pin: README states cleanup never re-sources the mid-build file" \
  grep -qF 'never re-sources `spawn.env` from disk' "$r10_readme"
check "R10-3 pin: README documents the R10-2 capture fallback immune to a mid-build refresh" \
  bash -c 'grep -qF "integrate_drain_env_val" "$1" && grep -qF "immune to a mid-build refresh" "$1"' _ "$r10_readme"
check "R10-3 pin: README documents the truthful 7200-vs-8000 warning" \
  bash -c 'grep -qF "7200 s) is below the deploy" "$1" && grep -qF "(8000 s)" "$1"' _ "$r10_readme"

# --- R11-2: README documents the zero-dot-source loader and narrowed funnel
check "R11-2 pin: README names load_checked_env_file as the startup loader" \
  grep -qF 'loads it exactly once at startup through' "$r10_readme"
check "R12-2 pin: README documents the single O_NONBLOCK open + S_ISREG FIFO fail-closed" \
  bash -c 'grep -qF "os.O_RDONLY | os.O_NONBLOCK" "$1" && grep -qF "stat.S_ISREG(os.fstat(fd).st_mode)" "$1" && grep -qF "mkfifo" "$1"' _ "$r10_readme"
check "R13-2 pin: README documents the LF-only split numbering + Unicode isspace U+2003 parity + boundary guard" \
  bash -c 'grep -qF "text.split(\"\\n\")" "$1" && grep -qF "U+2003 EM SPACE" "$1" && grep -qF "any(ch.isspace() for ch in" "$1" && grep -qF "U+2028, U+2029" "$1"' _ "$r10_readme"
check "R12-2 pin: README documents the NUL-delimited count/pairs/END stream" \
  grep -qF 'NUL-delimited stream of' "$r10_readme"
check "R12-2 pin: README documents the exact NUL reads (IFS= read -r -d '')" \
  grep -qF "IFS= read -r -d ''" "$r10_readme"
check "R12-2 pin: README requires the terminal END marker (wrapped line)" \
  bash -c 'grep -qF "and requires the terminal \`END\`" "$1" && grep -qF "marker, so a truncated or failed Python run" "$1"' _ "$r10_readme"
check "R13-2 pin: README documents the exact declare -p attribute-field preflight (--/-x only, empty-decl guard)" \
  bash -c 'grep -qF "_lce_decl=\$(declare -p \"\$_lce_k\" 2>/dev/null) || _lce_decl=\"\"" "$1" && grep -qF "_lce_attrs=\${_lce_decl#declare }" "$1" && grep -qF "_lce_attrs=\${_lce_attrs%% *}" "$1" && grep -qF -- "-- | -x) ;;" "$1" && grep -qF "guard is what lets the startup-scrubbed" "$1"' _ "$r10_readme"
check "R13-2 pin: README documents the unified four-mode engine, key allowlist, credential parity and failed latch" \
  bash -c 'grep -qF "one parser, one open guard and one" "$1" && grep -qF "^[A-Z][A-Z0-9_]*$" "$1" && grep -qF "load_credential_secret(cred_dir)" "$1" && grep -qF "(cst.st_mode & 0o077) == 0" "$1" && grep -qF "readonly verdict_file" "$1" && grep -qF "spawn_env_failed" "$1" && grep -qF "Round 13 (Mac24 Codex CR R12 closure)" "$1"' _ "$r10_readme"
check "R12-2 pin: README documents zero partial exports / _lce_i hijack / latch+UID protection" \
  bash -c 'grep -qF "ZERO partial" "$1" && grep -qF "_lce_i=999" "$1" && grep -qF "spawn_env_loaded=1" "$1" && grep -qF "readonly variable such as `UID`" "$1"' _ "$r10_readme"
check "R12-2 pin: README documents the --exec DB-source gate and inherited DB-key scrub" \
  bash -c 'grep -qF "PGPASSFILE" "$1" && grep -qF "CREDENTIALS_DIRECTORY/spawn.database-url" "$1" && grep -qF "exits 1 WITHOUT exec" "$1" && grep -qF "crates/spawn-cli/src/config.rs" "$1"' _ "$r10_readme"
check "R11-2 pin: README states the loader has no dot-source / eval / temp file" \
  grep -qF 'with no `.` dot-source, no `eval` and no temp file' "$r10_readme"
check "R11-2 pin: README narrows the funnel list to hold/landing/cleanup calls" \
  grep -qF 'These hold, landing, and cleanup spawn CLI calls' "$r10_readme"
check "R11-2 pin: README notes integrate --drain and staged init-db inherit env directly" \
  bash -c 'grep -qF "spawn integrate --drain" "$1" && grep -qF "spawn.staged init-db" "$1"' _ "$r10_readme"
check "R11-2 pin: README says deleting only the DRAIN assignment line is a valid edit" \
  grep -qF 'is a valid edit' "$r10_readme"
check "R11-2 pin: README says no caller override falls back to the compiled 7200 bound" \
  grep -qF 'compiled `7200` bound' "$r10_readme"
check "R11-2 pin: README keeps the startup-captured persisted-value diagnostic distinction" \
  grep -qF 'it keeps the startup-captured persisted value' "$r10_readme"
check "R11-2 pin: README documents fail-closed even under the EXIT trap set +e" \
  grep -qF 'trap'"'"'s `set +e`' "$r10_readme"
check "R11-2 pin: README documents the inherited caller DATABASE_URL differential" \
  bash -c 'grep -qF "caller already exports a" "$1" && grep -qF "DATABASE_URL" "$1"' _ "$r10_readme"

# --- R14 README contract wording (Mac24 Codex CR R13 closure) --------------
check "R14-README pin: new Round 14 closure section exists and names the 153-tooth suite" \
  bash -c 'grep -qF "Round 14 (Mac24 Codex CR R13 closure)" "$1" && grep -qF "R14-1..R14-9" "$1" && grep -qF "153-assertion" "$1"' _ "$r10_readme"
check "R14-README pin: policy prose documents the positive SPAWN_ allowlist and the exact four PG keys" \
  bash -c 'grep -qF "^SPAWN_[A-Z0-9_]+\$" "$1" && grep -qF "ALLOWED_PG_KEYS = frozenset((\"PGPASSFILE\", \"PGPORT\", \"PGUSER\", \"PGDATABASE\"))" "$1" && grep -qF "SPAWN_CONTROLLER_PIN_PID" "$1"' _ "$r10_readme"
check "R14-README pin: the old R13 regex survives only as explicitly superseded historical prose" \
  grep -qF '^[A-Z][A-Z0-9_]*$' "$r10_readme"
check "R14-README pin: reader prose documents the three NUL tokens and rc3/rc1 states" \
  bash -c 'grep -qF "found\\0<value>\\0END\\0" "$1" && grep -qF "absent\\0\\0END\\0" "$1" && grep -qF "missing\\0\\0END\\0" "$1"' _ "$r10_readme"
check "R14-README pin: reader prose documents the dynamic FD producer/PID and the stderr-safe close" \
  bash -c 'grep -qF "exec {_rev_fd}< <(checked_env_python" "$1" && grep -qF "_rev_pid=\$!" "$1" && grep -qF "exec {_rev_fd}>&- || true" "$1" && grep -qF "permanently send stderr to /dev/null" "$1"' _ "$r10_readme"
check "R14-README pin: loader prose documents the _lce_read_ok latch and producer wait/rc gate" \
  bash -c 'grep -qF "_lce_read_ok" "$1" && grep -qF "exec {_lce_fd}>&- || true" "$1" && grep -qF "_lce_rc" "$1"' _ "$r10_readme"
check "R14-README pin: exec scrub prose documents PG prefix arm, SCRUB_DB_KEYS and the startup \${!PG@} loop" \
  bash -c 'grep -qF "key.startswith(\"PG\")" "$1" && grep -qF "SCRUB_DB_KEYS" "$1" && grep -qF "\${!PG@}" "$1" && grep -qF "could not scrub inherited variable" "$1"' _ "$r10_readme"
check "R14-README pin: db-exec prose documents dispatch, timeout, conninfo/URI parsers and password hygiene" \
  bash -c 'grep -qF -e "--db-exec -- <cmd...>" "$1" && grep -qF "deploy_with_db" "$1" && grep -qF "PGCONNECT_TIMEOUT=10" "$1" && grep -qF "parse_db_uri" "$1" && grep -qF "parse_db_conninfo" "$1" && grep -qF "urllib.parse.unquote" "$1" && grep -qF "unquote_plus" "$1" && grep -qF "%70assword" "$1"' _ "$r10_readme"
check "R14-README pin: credential prose states the CR strip is nested in the LF branch and bare CR is rejected" \
  bash -c 'grep -qF "ONLY inside that" "$1" && grep -qF "bare trailing CR with no LF therefore survives and is rejected" "$1"' _ "$r10_readme"
check "R14-README pin: strictness prose contrasts the Python single-FD guards with Rust symlink_metadata/fs::read" \
  bash -c 'grep -qF "symlink_metadata" "$1" && grep -qF "os.O_NOFOLLOW" "$1" && grep -qF "64 KiB" "$1" && grep -qF "1 MiB" "$1"' _ "$r10_readme"

# --- R10-4: the updated selftest source carries the marker/Case-5 teeth -----
check "R10-4 pin: the R9 selftest run_case explicitly sets the R10 caller markers" \
  grep -qF 'integrate_drain_env_val="$caller"' "$r10_test_self"
check "R10-4 pin: the R9 selftest adds the R10-2 Case 5 mid-build-86000 tooth" \
  grep -qF 'R10-2 Case5' "$r10_test_self"
check "R10-4 pin: the R9 selftest summary reports 5 cases" \
  grep -qF 'all 5 R9/R10 stop_integrator derivation cases passed' "$r10_test_self"

# --- R11-1 behavioral teeth: the extracted REAL loader + helper -----------
# The R10 selftest is rewritten for R11: it runs under `set +e` exactly like
# the deploy's EXIT-trap context, sources the extracted load_checked_env_file
# and run_with_spawn_env bodies, and proves the complete fail-closed matrix.
cat > "$r5_tmpd/r10-selftest.sh" <<'R10SELF'
#!/bin/bash
# R12-1 teeth for checked_env_python + load_checked_env_file +
# run_with_spawn_env against the extracted REAL function bodies from
# deploy/deploy.sh. The loader never dot-sources or evals: one
# O_NONBLOCK + S_ISREG-checked Python open, strict grammar, a NUL stream,
# a bash pre-flight and deferred `export --` application; the latch-0
# helper runs checked_env_python --exec with DB-source enforcement and
# inherited-DB scrubbing. Matrix:
#   A. latch=1 + poisoned/deleted file -> child gets the startup env; the
#      poison payload is inert and the child runs (the R10 P1 regression).
#   B. latch=0 + empty / single-quoted / double-quoted / plain -> exact vals;
#      every B fixture carries a file-established SPAWN_DATABASE_URL so the
#      R12 --exec DB gate passes.
#   C. latch=0 + POISON=$(touch ...) -> rc!=0; poison + child sentinels absent.
#   D. latch=0 + missing file with inherited caller DATABASE_URL -> rc!=0 and
#      the child never runs (fail-closed even under set +e with caller env).
#   E. latch=0 + directory / chmod 000 unreadable -> rc!=0 child never runs.
#   F. grammar rejection matrix (CR / export prefix / bad quotes / metachars /
#      backslash-continued comment / garbage line).
#   G. R12 P1-1: valid file WITHOUT a DB source + inherited caller
#      SPAWN_DATABASE_URL -> run helper rc!=0, child never runs (scrub+gate).
#   H. R14 P1-1: a `_lce_i=999` file key is filtered by the positive
#      allowlist; loader rc0 exports only SPAWN_DATABASE_URL and the local
#      loop index does not leak into the caller.
#   I. R14 P1-1: R12_PARTIAL + spawn_env_loaded=1 + UID=0 are filtered while
#      the DB URL loads (I1); an allowlisted SPAWN_R14_RO that is readonly
#      in the caller is refused by the declare -p field check with zero
#      partial exports (I2).
#   J. R12 P1-4: mkfifo spawn.env -> both loader and run helper fail closed
#      under `timeout 3` without blocking.
#   K. R13/R14 P1-3/P1-5: one mkfifo fails closed in <1000ms on ALL FOUR
#      paths (check_env_file, read_env_var_from_file [R14 rc1 silent arm],
#      load_checked_env_file, run_with_spawn_env).
#   L. R14 P1-1: positive allowlist filters SECONDS/R13_BEFORE (L1/L2,
#      loader rc0 + DB exported); exact declare -p attribute field refuses
#      `declare -i SPAWN_R14_INT` without overwrite/partial (L3); plain `--`
#      and exported `-x` SPAWN_R14_SPACE_* scalars whose value contains
#      "r " are accepted (the old declare-glob false-positive regression).
#   M. R14 P1-1: hostile-key matrix (POSIXLY_CORRECT/BASH_*/PATH/verdict_file/
#      SECONDS/UID/PGHOST*/PGPASSWORD/PGSERVICE/PGOPTIONS/ANTHROPIC_*/RUST_LOG/
#      foo/LD_PRELOAD/PIN) with a DB URL -> dump rc0 with exactly the six
#      allowlisted pairs and zero secret bytes; --exec child env matches;
#      no_proxy is filtered and unseen by the child.
#   N. R14 P1-3/P1-4: 0600 CREDENTIALS_DIRECTORY/spawn.database-url resolves
#      the file DB source in --dump/--exec/loader, overriding a decoy URL;
#      CREDENTIALS_DIRECTORY is absent from the stream, the child env and
#      the loader's exported environment.
#   O. R13 P1-4: spawn_env_failed=1 makes run_with_spawn_env return 1 at once
#      with no child even when a valid spawn.env exists.
#   P. R13 P2-1: symlink / 0644 / empty / multiline spawn.database-url all
#      fail closed in both --dump and --exec with the child absent.
#   Q. R13 P2-2: unquoted U+2003 EM SPACE rejected with the identical
#      file:line:why by check_env_file and load_checked_env_file, no key leak.
# R14-1..R14-9 additional teeth live in the separate r14-selftest.sh block.
set -u
set +e
work=${1:?usage: r13-selftest.sh <workdir> <run-env.fn> <load-env.fn> <check-env-python.fn> <check-env.fn> <read-env-var.fn>}
runfn=${2:?}
loadfn=${3:?}
pyfn=${4:?}
checkfn=${5:?}
readfn=${6:?}
# shellcheck disable=SC1090
. "$pyfn"
# shellcheck disable=SC1090
. "$loadfn"
# shellcheck disable=SC1090
. "$runfn"
# shellcheck disable=SC1090
. "$checkfn"
# shellcheck disable=SC1090
. "$readfn"
# check_env_file delegates a refusal to the deploy `die`; the selftest stub
# records the message and returns instead of terminating the matrix.
missions=r13-missions
die() { printf 'r13-die: %s\n' "$*" >&2; return 1; }
r11f_fail=0
r11f_n=0
r11f_ok() { r11f_n=$((r11f_n + 1)); printf 'r13-selftest ok %02d: %s\n' "$r11f_n" "$1"; }
r11f_bad() { r11f_fail=$((r11f_fail + 1)); printf 'r13-selftest FAIL: %s\n' "$1"; }
r13_ms() { date +%s%3N; }

write_env() { # <file> <literal-content>
  printf '%s\n' "$2" >"$1"
  chmod 600 "$1"
}

# --- A1: latch=1 + cmd-sub poison file: startup env passthrough, poison inert
a1="$work/a1-loaded1-poison"; mkdir -p "$a1/live"
a1_psent="$a1/pwned"; a1_csent="$a1/child-ran"
printf '%s\n' "POISON=\$(touch '$a1_psent')" >"$a1/live/spawn.env"
printf '%s\n' 'R11_KEEP=from-file' >>"$a1/live/spawn.env"
chmod 600 "$a1/live/spawn.env"
live="$a1/live"; spawn_env_loaded=1
export R11_KEEP=startup-value R11_CHILD_SENTINEL="$a1_csent"
rc=0
out=$(run_with_spawn_env sh -c 'touch "$R11_CHILD_SENTINEL"; printf "%s" "$R11_KEEP"') || rc=$?
if [ "$rc" -ne 0 ]; then
  r11f_bad "A1 loaded=1 poison helper rc=$rc"
elif [ "$out" != "startup-value" ]; then
  r11f_bad "A1 expected startup-value passthrough, got [$out]"
elif [ ! -e "$a1_csent" ]; then
  r11f_bad "A1 child did not run"
elif [ -e "$a1_psent" ]; then
  r11f_bad "A1 poison command substitution executed with latch=1"
else
  r11f_ok "A1 loaded=1 + poisoned file: startup env passthrough, child ran, poison inert"
fi

# --- A2: latch=1 + deleted file: child still runs on the startup environment
a2="$work/a2-loaded1-missing"; mkdir -p "$a2/live"
a2_csent="$a2/child-ran"
live="$a2/live"; spawn_env_loaded=1
export R11_KEEP=startup-value2 R11_CHILD_SENTINEL="$a2_csent"
rc=0
out=$(run_with_spawn_env sh -c 'touch "$R11_CHILD_SENTINEL"; printf "%s" "$R11_KEEP"') || rc=$?
if [ "$rc" -ne 0 ]; then
  r11f_bad "A2 loaded=1 missing helper rc=$rc"
elif [ "$out" != "startup-value2" ]; then
  r11f_bad "A2 expected startup-value2, got [$out]"
elif [ ! -e "$a2_csent" ]; then
  r11f_bad "A2 child did not run despite latch=1"
else
  r11f_ok "A2 loaded=1 + deleted file: child runs on captured startup env"
fi

# --- B: latch=0 valid grammar arms -> exact values reach the child
b_case() { # <name> <content> <expected>
  local name=$1 content=$2 expected=$3
  local d="$work/b-$name"; mkdir -p "$d/live"
  # R12: the latch-0 helper runs checked_env_python --exec, which scrubs
  # inherited DB vars and requires the validated FILE to establish the DB
  # source; every B fixture therefore appends a valid SPAWN_DATABASE_URL.
  { printf '%s\n' "$content"; printf '%s\n' "SPAWN_DATABASE_URL='postgres://test/db'"; } >"$d/live/spawn.env"
  chmod 600 "$d/live/spawn.env"
  live="$d/live"; spawn_env_loaded=0
  unset SPAWN_R14_V
  local rc=0 out
  out=$(run_with_spawn_env sh -c 'printf "%s" "$SPAWN_R14_V"') || rc=$?
  if [ "$rc" -ne 0 ]; then
    r11f_bad "B/$name helper rc=$rc for content $(printf '%q' "$content")"
  elif [ "$out" != "$expected" ]; then
    r11f_bad "B/$name expected [$expected], got [$out]"
  else
    r11f_ok "B/$name exact value [$expected]"
  fi
}
b_case empty '' ''
b_case single "SPAWN_R14_V='single quoted value'" 'single quoted value'
b_case double 'SPAWN_R14_V="double quoted value"' 'double quoted value'
b_case plain 'SPAWN_R14_V=plain-value' 'plain-value'

# --- C: latch=0 + cmd-sub poison -> non-zero, payload + child both absent
c="$work/c-poison"; mkdir -p "$c/live"
c_psent="$c/pwned"; c_csent="$c/child-ran"
printf '%s\n' "POISON=\$(touch '$c_psent')" >"$c/live/spawn.env"
chmod 600 "$c/live/spawn.env"
live="$c/live"; spawn_env_loaded=0
export R11_CHILD_SENTINEL="$c_csent"
rc=0
run_with_spawn_env sh -c 'touch "$R11_CHILD_SENTINEL"' >/dev/null 2>&1 || rc=$?
if [ "$rc" -eq 0 ]; then
  r11f_bad "C poison file accepted by the R11 fail-closed loader"
elif [ -e "$c_psent" ]; then
  r11f_bad "C poison command substitution executed"
elif [ -e "$c_csent" ]; then
  r11f_bad "C child ran despite rejected env"
else
  r11f_ok "C loaded=0 cmd-sub poison: rc=$rc fail-closed, payload and child absent"
fi

# --- D: latch=0 + missing file + inherited caller DATABASE_URL -------------
d="$work/d-missing"; mkdir -p "$d/live"
d_csent="$d/child-ran"
live="$d/live"; spawn_env_loaded=0
export DATABASE_URL='postgres://caller:inherited@127.0.0.1:56452/never'
export R11_CHILD_SENTINEL="$d_csent"
rc=0
run_with_spawn_env sh -c 'touch "$R11_CHILD_SENTINEL"; printf "%s" "$DATABASE_URL"' >/dev/null 2>&1 || rc=$?
if [ "$rc" -eq 0 ]; then
  r11f_bad "D missing env accepted despite inherited DATABASE_URL"
elif [ -e "$d_csent" ]; then
  r11f_bad "D child ran despite missing env file"
else
  r11f_ok "D loaded=0 missing file + caller DATABASE_URL: rc=$rc, child never runs"
fi
if [ "${DATABASE_URL-}" = 'postgres://caller:inherited@127.0.0.1:56452/never' ]; then
  r11f_ok "D caller DATABASE_URL remains exported in the parent shell"
else
  r11f_bad "D caller DATABASE_URL was mutated"
fi

# --- E1: env path is a directory -> /dev/fd/8 regular-file guard rejects ----
e1="$work/e1-dir"; mkdir -p "$e1/live/spawn.env"
e1_csent="$e1/child-ran"
live="$e1/live"; spawn_env_loaded=0
export R11_CHILD_SENTINEL="$e1_csent"
rc=0
run_with_spawn_env sh -c 'touch "$R11_CHILD_SENTINEL"' >/dev/null 2>&1 || rc=$?
if [ "$rc" -eq 0 ]; then
  r11f_bad "E1 directory-as-env accepted"
elif [ -e "$e1_csent" ]; then
  r11f_bad "E1 child ran for directory env"
else
  r11f_ok "E1 directory env rejected by /dev/fd/8 regular-file guard (rc=$rc)"
fi

# --- E2: chmod 000 unreadable -> open fails closed (root bypasses DAC) ------
e2="$work/e2-unread"; mkdir -p "$e2/live"
write_env "$e2/live/spawn.env" 'R11_V=secret'
chmod 000 "$e2/live/spawn.env"
e2_csent="$e2/child-ran"
live="$e2/live"; spawn_env_loaded=0
export R11_CHILD_SENTINEL="$e2_csent"
rc=0
run_with_spawn_env sh -c 'touch "$R11_CHILD_SENTINEL"' >/dev/null 2>&1 || rc=$?
chmod 600 "$e2/live/spawn.env"
if [ "$(id -u)" -eq 0 ]; then
  r11f_ok "E2 chmod-000 tooth skipped under root (DAC override); live verification runs non-root"
elif [ "$rc" -eq 0 ]; then
  r11f_bad "E2 unreadable chmod-000 env accepted"
elif [ -e "$e2_csent" ]; then
  r11f_bad "E2 child ran for unreadable env"
else
  r11f_ok "E2 chmod-000 unreadable env rejected at open (rc=$rc), child absent"
fi

# --- F: grammar rejection matrix against the loader directly ----------------
f_lines=(
  $'FOO=bar\r'
  'export FOO=bar'
  "FOO='unclosed"
  'FOO="bad$x"'
  'FOO="bad`x`"'
  '# comment with backslash \'
  'notanassignment'
  'FOO=bar; touch /tmp/x'
  'FOO=bar baz'
  'FOO=bar$(touch /tmp/x)'
)
f_i=0
for f_line in "${f_lines[@]}"; do
  f_i=$((f_i + 1))
  f="$work/f-grammar-$f_i"; mkdir -p "$f/live"
  printf '%s\n' "$f_line" >"$f/live/spawn.env"
  chmod 600 "$f/live/spawn.env"
  if load_checked_env_file "$f/live/spawn.env" 2>/dev/null; then
    r11f_bad "F grammar accepted: $(printf '%q' "$f_line")"
  else
    r11f_ok "F grammar rejected: $(printf '%q' "$f_line")"
  fi
  rm -rf "$f"
done

# --- G (R12 P1-1): valid file with NO DB source + inherited caller URL ------
# checked_env_python --exec must scrub the caller SPAWN_DATABASE_URL and
# refuse to run the child when the validated file does not establish a DB
# source itself (the R11 gap: a grammar-valid file without a DB key let the
# cleanup CLI inherit the caller's database URL).
g="$work/g-no-db-source"; mkdir -p "$g/live"
g_csent="$g/child-ran"
printf '%s\n' "R12_G_MARK=from-file" >"$g/live/spawn.env"
chmod 600 "$g/live/spawn.env"
live="$g/live"; spawn_env_loaded=0
unset SPAWN_DATABASE_URL
export SPAWN_DATABASE_URL='postgres://caller/never'
export R12_G_CHILD_SENTINEL="$g_csent"
g_rc=0
run_with_spawn_env sh -c 'touch "$R12_G_CHILD_SENTINEL"' >/dev/null 2>&1 || g_rc=$?
if [ "$g_rc" -eq 0 ]; then
  r11f_bad "G P1-1 valid no-DB file + caller SPAWN_DATABASE_URL: helper rc=0 (DB gate open)"
elif [ -e "$g_csent" ]; then
  r11f_bad "G P1-1 child ran despite no file-established DB source"
else
  r11f_ok "G P1-1 valid no-DB file + inherited caller URL: rc=$g_rc fail-closed, child absent, caller URL scrubbed"
fi
unset SPAWN_DATABASE_URL R12_G_CHILD_SENTINEL

# --- H (R14 P1-1): a _lce_i file key is filtered by the positive policy ----
# The --dump resolver emits ONLY SPAWN_* (minus the pin key) + the four PG
# keys, so the loop-index-shaped `_lce_i=999` never reaches the bash loader.
# The loader therefore succeeds and exports only the DB URL; its own local
# loop index must not leak into the caller shell. The bash `_lce_*` case arm
# remains as defense-in-depth for a tampered/stub stream (exercised in R14-9).
h="$work/h-lce-filtered"; mkdir -p "$h/live"
printf '%s\n' '_lce_i=999' "SPAWN_DATABASE_URL='postgres://real/db'" >"$h/live/spawn.env"
chmod 600 "$h/live/spawn.env"
unset _lce_i SPAWN_DATABASE_URL
h_rc=0
load_checked_env_file "$h/live/spawn.env" 2>"$h/load.err" || h_rc=$?
if [ "$h_rc" -ne 0 ]; then
  r11f_bad "H R14 _lce_i file key filtered but loader rc=$h_rc: $(cat "$h/load.err" 2>/dev/null)"
elif [ "${SPAWN_DATABASE_URL-}" != "postgres://real/db" ]; then
  r11f_bad "H R14 expected SPAWN_DATABASE_URL=postgres://real/db exported, got [${SPAWN_DATABASE_URL-<unset>}]"
elif [ -n "${_lce_i-}" ]; then
  r11f_bad "H R14 loader leaked _lce_i=${_lce_i} into the caller shell"
else
  r11f_ok "H R14 _lce_i=999 filtered by positive allowlist; loader rc0 exports only SPAWN_DATABASE_URL; loop index not leaked"
fi
unset SPAWN_DATABASE_URL

# --- I1 (R14 P1-1): non-allowlisted latch/protected names are filtered ------
# R14 positive policy: R12_PARTIAL, the lowercase spawn_env_loaded latch name
# and UID are syntactically valid but never emitted by --dump, so the loader
# never sees them. With an allowlisted DB URL present the load succeeds, the
# caller latch is untouched (stays 0), and only the DB URL is exported.
i1="$work/i1-latch-uid"; mkdir -p "$i1/live"
printf '%s\n' 'R12_PARTIAL=leaked' 'spawn_env_loaded=1' 'UID=0' "SPAWN_DATABASE_URL='postgres://test/db'" >"$i1/live/spawn.env"
chmod 600 "$i1/live/spawn.env"
unset R12_PARTIAL SPAWN_DATABASE_URL
spawn_env_loaded=0
i1_rc=0
load_checked_env_file "$i1/live/spawn.env" 2>"$i1/load.err" || i1_rc=$?
if [ "$i1_rc" -ne 0 ]; then
  r11f_bad "I1 R14 filtered-name fixture loader rc=$i1_rc: $(cat "$i1/load.err" 2>/dev/null)"
elif [ "${spawn_env_loaded-}" != "0" ]; then
  r11f_bad "I1 R14 spawn_env_loaded corrupted to [${spawn_env_loaded-}] (file latch key must be filtered)"
elif [ -n "${R12_PARTIAL-}" ]; then
  r11f_bad "I1 R14 R12_PARTIAL partially exported as [$R12_PARTIAL]"
elif [ "${SPAWN_DATABASE_URL-}" != "postgres://test/db" ]; then
  r11f_bad "I1 R14 allowlisted DB URL not exported: [${SPAWN_DATABASE_URL-<unset>}]"
else
  r11f_ok "I1 R14 R12_PARTIAL+spawn_env_loaded=1+UID=0 filtered; loader rc0, latch stays 0, only SPAWN_DATABASE_URL exported"
fi
unset SPAWN_DATABASE_URL

# --- I2 (R14 P1-1): an allowlisted key that is a shell readonly/-i var is
# refused by the exact declare -p attribute field BEFORE any export (zero
# partial): the DB URL later in the stream must not be exported either. ----
i2="$work/i2-readonly-int"; mkdir -p "$i2/live"
printf '%s\n' 'SPAWN_R14_RO=7' "SPAWN_DATABASE_URL='postgres://test/db'" >"$i2/live/spawn.env"
chmod 600 "$i2/live/spawn.env"
unset SPAWN_DATABASE_URL
declare -r SPAWN_R14_RO=42
spawn_env_loaded=0
i2_rc=0
load_checked_env_file "$i2/live/spawn.env" 2>"$i2/load.err" || i2_rc=$?
if [ "$i2_rc" -eq 0 ]; then
  r11f_bad "I2 R14 SPAWN_R14_RO readonly file assignment accepted by attribute preflight"
elif [ "${SPAWN_R14_RO-}" != "42" ]; then
  r11f_bad "I2 R14 readonly var overwritten to [$SPAWN_R14_RO] despite refusal"
elif [ -n "${SPAWN_DATABASE_URL-}" ]; then
  r11f_bad "I2 R14 failed load partially exported SPAWN_DATABASE_URL=[$SPAWN_DATABASE_URL]"
else
  r11f_ok "I2 R14 declare -r SPAWN_R14_RO=42: attrs '-r' refused rc=$i2_rc, value stays 42, zero partial (DB URL not exported)"
fi
unset SPAWN_DATABASE_URL

# --- J (R12 P1-4): a FIFO spawn.env must fail closed within timeout 3 -----
j="$work/j-fifo"; mkdir -p "$j/live"
mkfifo "$j/live/spawn.env"
j_l0=$SECONDS
j_load_rc=0
timeout 3 bash -c 'set +e; . "$1"; . "$2"; load_checked_env_file "$3"' _ "$pyfn" "$loadfn" "$j/live/spawn.env" >/dev/null 2>&1 || j_load_rc=$?
j_load_dt=$((SECONDS - j_l0))
j_csent="$j/child-ran"
j_r0=$SECONDS
j_run_rc=0
timeout 3 bash -c 'set +e; . "$1"; . "$2"; . "$3"; live="$4"; spawn_env_loaded=0; R12_J_SENTINEL="$5"; export R12_J_SENTINEL; run_with_spawn_env sh -c "touch \"\$R12_J_SENTINEL\""' _ "$pyfn" "$loadfn" "$runfn" "$j/live" "$j_csent" >/dev/null 2>&1 || j_run_rc=$?
j_run_dt=$((SECONDS - j_r0))
if [ "$j_load_rc" -eq 0 ] || [ "$j_load_rc" -eq 124 ]; then
  r11f_bad "J P1-4 FIFO load did not fail closed (rc=$j_load_rc, ${j_load_dt}s)"
elif [ "$j_run_rc" -eq 0 ] || [ "$j_run_rc" -eq 124 ]; then
  r11f_bad "J P1-4 FIFO run helper did not fail closed (rc=$j_run_rc, ${j_run_dt}s)"
elif [ -e "$j_csent" ]; then
  r11f_bad "J P1-4 child ran against a FIFO env"
elif [ "$j_load_dt" -ge 3 ] || [ "$j_run_dt" -ge 3 ]; then
  r11f_bad "J P1-4 FIFO teeth approached the timeout (load ${j_load_dt}s run ${j_run_dt}s)"
else
  r11f_ok "J P1-4 mkfifo: load rc=$j_load_rc (${j_load_dt}s) + run rc=$j_run_rc (${j_run_dt}s) both fail closed, child absent"
fi
rm -f "$j/live/spawn.env"

# ===========================================================================
# R13 K-Q: permanent closure of Mac24 Codex CR R12 P1-1..P1-5 + P2-1/P2-2.
# ===========================================================================

# --- K (R13 P1-5): one mkfifo fails closed in <1000ms on ALL FOUR paths --
k="$work/k-fifo-all-paths"; mkdir -p "$k/live"
k_fifo="$k/live/spawn.env"; mkfifo "$k_fifo"
# K1: check_env_file -> engine --check regular-file guard -> die delegation.
k_t0=$(r13_ms); k_rc=0
check_env_file "$k_fifo" >"$k/check.out" 2>"$k/check.err" || k_rc=$?
k_dt=$(( $(r13_ms) - k_t0 ))
if [ "$k_rc" -eq 0 ] || [ "$k_dt" -ge 1000 ]; then
  r11f_bad "K1 P1-5 check_env_file FIFO rc=$k_rc ${k_dt}ms (want rc!=0 <1000ms)"
elif grep -qF "is not a regular file" "$k/check.err"; then
  r11f_ok "K1 P1-5 check_env_file mkfifo: rc=$k_rc ${k_dt}ms, guard message via die"
else
  r11f_bad "K1 P1-5 check_env_file FIFO rc=$k_rc ${k_dt}ms but guard message missing: $(cat "$k/check.err" 2>/dev/null)"
fi
# K2: read_env_var_from_file -> engine --get on a FIFO takes the R14
# "other guard failure -> NO output, exit 1" arm; the dynamic-FD reader
# maps the empty stream + producer rc1 to return 1 with found=0/out empty,
# all in <1000ms (the old R13 rc0 found=0 contract is superseded by P1-3).
k_t0=$(r13_ms); k_rout=""; k_rfound="x"; k_rc=0
read_env_var_from_file "$k_fifo" SOME_KEY k_rout k_rfound || k_rc=$?
k_dt=$(( $(r13_ms) - k_t0 ))
if [ "$k_rc" -ne 1 ] || [ "$k_rfound" != "0" ] || [ -n "$k_rout" ] || [ "$k_dt" -ge 1000 ]; then
  r11f_bad "K2 P1-3 read_env_var_from_file FIFO rc=$k_rc (want 1) found=[$k_rfound] out=[$k_rout] ${k_dt}ms"
else
  r11f_ok "K2 P1-3 read_env_var_from_file mkfifo: silent rc1 arm mapped to return 1 found=0 out-empty in ${k_dt}ms, no hang"
fi
# K3: load_checked_env_file -> --dump stream fails at the count read.
k_t0=$(r13_ms); k_lrc=0
load_checked_env_file "$k_fifo" >"$k/load.out" 2>"$k/load.err" || k_lrc=$?
k_dt=$(( $(r13_ms) - k_t0 ))
if [ "$k_lrc" -eq 0 ] || [ "$k_lrc" -eq 124 ] || [ "$k_dt" -ge 1000 ]; then
  r11f_bad "K3 P1-5 load_checked_env_file FIFO rc=$k_lrc ${k_dt}ms"
else
  r11f_ok "K3 P1-5 load_checked_env_file mkfifo: rc=$k_lrc ${k_dt}ms fail-closed before exports"
fi
# K4: run_with_spawn_env latch-0 -> engine --exec refuses, child absent.
k_csent="$k/child-ran"; rm -f "$k_csent"
k_t0=$(r13_ms); k_rrc=0
live="$k/live"; spawn_env_loaded=0; spawn_env_failed=0
R13_K_SENTINEL="$k_csent"; export R13_K_SENTINEL
run_with_spawn_env sh -c 'touch "$R13_K_SENTINEL"' >"$k/run.out" 2>"$k/run.err" || k_rrc=$?
k_dt=$(( $(r13_ms) - k_t0 ))
unset R13_K_SENTINEL
if [ "$k_rrc" -eq 0 ] || [ "$k_rrc" -eq 124 ] || [ "$k_dt" -ge 1000 ] || [ -e "$k_csent" ]; then
  r11f_bad "K4 P1-5 run_with_spawn_env FIFO rc=$k_rrc ${k_dt}ms sentinel=$([ -e "$k_csent" ] && echo yes || echo no)"
else
  r11f_ok "K4 P1-5 run_with_spawn_env mkfifo: rc=$k_rrc ${k_dt}ms, child absent"
fi
rm -f "$k_fifo"

# --- L (R14 P1-1): positive allowlist + exact declare -p attribute field --
# L1/L2: SECONDS=1+1 / SECONDS=abc and the earlier R13_BEFORE pair are valid
# grammar but NOT in the R14 positive allowlist, so --dump filters them. With
# the DB URL present the loader succeeds, exports only the DB URL, and the
# shell's special SECONDS variable keeps its numeric ticking value.
for l_i in 1 2; do
  if [ "$l_i" -eq 1 ]; then l_sec='SECONDS=1+1'; else l_sec='SECONDS=abc'; fi
  l="$work/l-sec-$l_i"; mkdir -p "$l/live"
  printf '%s\n' 'R13_BEFORE=1' "$l_sec" "SPAWN_DATABASE_URL='postgres://test/db'" >"$l/live/spawn.env"; chmod 600 "$l/live/spawn.env"
  unset R13_BEFORE SPAWN_DATABASE_URL
  l_rc=0
  load_checked_env_file "$l/live/spawn.env" >/dev/null 2>&1 || l_rc=$?
  if [ "$l_rc" -ne 0 ] || [ -n "${R13_BEFORE-}" ] || [ "${SPAWN_DATABASE_URL-}" != "postgres://test/db" ]; then
    r11f_bad "L$l_i R14 $l_sec filtered-load rc=$l_rc R13_BEFORE=[${R13_BEFORE-<unset>}] DB=[${SPAWN_DATABASE_URL-<unset>}]"
  elif [[ ! "$SECONDS" =~ ^[0-9]+$ ]]; then
    r11f_bad "L$l_i R14 shell SECONDS corrupted to [$SECONDS]"
  else
    r11f_ok "L$l_i R14 $l_sec + R13_BEFORE filtered by the positive allowlist; loader rc0, DB exported, shell SECONDS intact"
  fi
  unset SPAWN_DATABASE_URL
  rm -rf "$l"
done
# L3: an allowlisted SPAWN_ integer var that is `declare -i` in the caller
# must be refused by the attribute parse and must not be overwritten; the DB
# URL later in the stream is not exported (pre-flight finishes before export).
l3="$work/l3-attr-int"; mkdir -p "$l3/live"
printf '%s\n' 'SPAWN_R14_INT=7' "SPAWN_DATABASE_URL='postgres://test/db'" >"$l3/live/spawn.env"; chmod 600 "$l3/live/spawn.env"
unset SPAWN_R14_INT SPAWN_DATABASE_URL
declare -i SPAWN_R14_INT=42
l3_rc=0
load_checked_env_file "$l3/live/spawn.env" >/dev/null 2>&1 || l3_rc=$?
if [ "$l3_rc" -eq 0 ]; then
  r11f_bad "L3 R14 declare -i SPAWN_R14_INT file assignment accepted by attribute preflight"
elif [ "$SPAWN_R14_INT" != "42" ]; then
  r11f_bad "L3 R14 integer var overwritten to [$SPAWN_R14_INT] despite refusal"
elif [ -n "${SPAWN_DATABASE_URL-}" ]; then
  r11f_bad "L3 R14 failed load partially exported SPAWN_DATABASE_URL=[$SPAWN_DATABASE_URL]"
else
  r11f_ok "L3 R14 declare -i SPAWN_R14_INT: attrs field '-i' refused rc=$l3_rc, value stays 42, zero partial"
fi
unset SPAWN_R14_INT SPAWN_DATABASE_URL
# L4: plain `declare --` scalar (allowlisted name) whose CURRENT value
# contains "r " — the old glob matched the value and false-rejected it; the
# attribute-field parse reads only the first field after `declare `.
l4="$work/l4-plain-rspace"; mkdir -p "$l4/live"
printf '%s\n' "SPAWN_R14_SPACE_PLAIN='file has r inside too'" "SPAWN_DATABASE_URL='postgres://test/db'" >"$l4/live/spawn.env"; chmod 600 "$l4/live/spawn.env"
SPAWN_R14_SPACE_PLAIN='shell has r inside'
unset SPAWN_DATABASE_URL
l4_rc=0
load_checked_env_file "$l4/live/spawn.env" >/dev/null 2>&1 || l4_rc=$?
if [ "$l4_rc" -ne 0 ]; then
  r11f_bad "L4 R14 plain scalar with 'r ' in value falsely rejected rc=$l4_rc (old glob regression)"
elif [ "$SPAWN_R14_SPACE_PLAIN" != "file has r inside too" ]; then
  r11f_bad "L4 R14 plain scalar not applied: [$SPAWN_R14_SPACE_PLAIN]"
else
  r11f_ok "L4 R14 plain declare -- SPAWN_R14_SPACE_PLAIN whose value contains 'r ' accepted; file value applied"
fi
unset SPAWN_R14_SPACE_PLAIN SPAWN_DATABASE_URL
# L5: exported `declare -x` scalar with the same "r " value shape.
l5="$work/l5-export-rspace"; mkdir -p "$l5/live"
printf '%s\n' "SPAWN_R14_SPACE_EXP='file exported r value'" "SPAWN_DATABASE_URL='postgres://test/db'" >"$l5/live/spawn.env"; chmod 600 "$l5/live/spawn.env"
export SPAWN_R14_SPACE_EXP='shell exported r inside'
unset SPAWN_DATABASE_URL
l5_rc=0
load_checked_env_file "$l5/live/spawn.env" >/dev/null 2>&1 || l5_rc=$?
if [ "$l5_rc" -ne 0 ]; then
  r11f_bad "L5 R14 exported -x scalar with 'r ' in value falsely rejected rc=$l5_rc"
elif [ "$SPAWN_R14_SPACE_EXP" != "file exported r value" ]; then
  r11f_bad "L5 R14 exported scalar not applied: [$SPAWN_R14_SPACE_EXP]"
else
  r11f_ok "L5 R14 exported declare -x SPAWN_R14_SPACE_EXP whose value contains 'r ' accepted; file value applied"
fi
unset SPAWN_R14_SPACE_EXP SPAWN_DATABASE_URL

# --- M (R14 P1-1): the positive allowlist FILTERS hostile keys -----------
# A syntactically valid hostile file that ALSO establishes the DB source is
# dumped/executed rc0: every non-allowlisted key is dropped from the NUL
# stream and from the --exec child environment, while exactly the six
# allowlisted pairs survive (SPAWN_OTHER_VAR + the four PG keys + the
# resolved DB URL). This lockstep-replaces the R13 "reject verdict_file/foo"
# teeth that encoded the old uppercase+denylist policy.
m="$work/m-policy"; mkdir -p "$m"
m_hostile="$m/hostile.env"
cat >"$m_hostile" <<'MEOF'
POSIXLY_CORRECT=1
BASH_ARGV0=evil
BASH_XTRACEFD=9
PATH=/tmp/evil-bin
verdict_file=/tmp/evil-verdict
SECONDS=abc
UID=0
PGHOSTADDR=10.0.0.99
PGHOST=10.0.0.1
PGPASSWORD=secretpg
PGSERVICE=evilsvc
PGOPTIONS='-c x'
ANTHROPIC_API_KEY=sk-test-secret
RUST_LOG=debug
foo=bar
LD_PRELOAD=/tmp/x.so
SPAWN_CONTROLLER_PIN_PID=12345
SPAWN_OTHER_VAR=keep-me
PGPASSFILE=/tmp/pgpass
PGPORT=56458
PGUSER=pguser
PGDATABASE=pgdb
SPAWN_DATABASE_URL='postgres://test/db'
MEOF
chmod 600 "$m_hostile"
# Strip any same-named inherited vars so a child key can only originate in the
# file; PATH is kept (the exec wrapper resolves `env` via it) and checked by
# value below.
unset POSIXLY_CORRECT BASH_ARGV0 BASH_XTRACEFD verdict_file SECONDS UID \
  PGHOSTADDR PGHOST PGPASSWORD PGSERVICE PGOPTIONS ANTHROPIC_API_KEY \
  RUST_LOG foo LD_PRELOAD SPAWN_CONTROLLER_PIN_PID no_proxy NO_PROXY 2>/dev/null || true
m_drc=0
checked_env_python --dump "$m_hostile" >"$m/dump.bin" 2>"$m/dump.err" || m_drc=$?
m_bad=0
if [ "$m_drc" -ne 0 ]; then
  r11f_bad "M R14 hostile+DB dump rc=$m_drc (want 0: filter not whole-file reject): $(cat "$m/dump.err" 2>/dev/null)"
  m_bad=1
else
  m_keys_ok=0
  m_keys_out=$(python3 - "$m/dump.bin" <<'MPY'
import sys
d = open(sys.argv[1], 'rb').read()
t = d.split(b'\0')
n = int(t[0]); i = 1; pairs = {}; order = []
for _ in range(n):
    k = t[i].decode(); v = t[i+1].decode(); i += 2
    pairs[k] = v; order.append(k)
assert t[i] == b'END', t[i:]
assert order == ['SPAWN_OTHER_VAR', 'PGPASSFILE', 'PGPORT', 'PGUSER', 'PGDATABASE', 'SPAWN_DATABASE_URL'], order
assert pairs['SPAWN_OTHER_VAR'] == 'keep-me'
assert pairs['PGPASSFILE'] == '/tmp/pgpass'
assert pairs['PGPORT'] == '56458'
assert pairs['PGUSER'] == 'pguser'
assert pairs['PGDATABASE'] == 'pgdb'
assert pairs['SPAWN_DATABASE_URL'] == 'postgres://test/db'
for blob in (b'/tmp/evil-bin', b'/tmp/evil-verdict', b'10.0.0.99', b'10.0.0.1',
             b'secretpg', b'sk-test-secret', b'evilsvc', b'/tmp/x.so', b'12345',
             b'BASH_ARGV0', b'ANTHROPIC_API_KEY', b'LD_PRELOAD', b'PGHOSTADDR',
             b'PGPASSWORD', b'SPAWN_CONTROLLER_PIN_PID'):
    assert blob not in d, blob
print('M dump exact key-set + zero hostile bytes OK')
MPY
) && m_keys_ok=1 || m_keys_ok=0
  if [ "$m_keys_ok" -ne 1 ]; then
    r11f_bad "M R14 dump NUL key-set/secret parse failed: $m_keys_out"
    m_bad=1
  else
    r11f_ok "M R14 --dump emits exactly the 6 allowlisted pairs in file order; zero hostile key/value bytes"
  fi
  m_erc=0
  checked_env_python --exec "$m_hostile" -- env >"$m/exec-env.txt" 2>"$m/exec-err.txt" || m_erc=$?
  if [ "$m_erc" -ne 0 ]; then
    r11f_bad "M R14 hostile --exec rc=$m_erc: $(cat "$m/exec-err.txt" 2>/dev/null)"
    m_bad=1
  else
    for m_k in POSIXLY_CORRECT BASH_ARGV0 BASH_XTRACEFD verdict_file SECONDS UID \
      PGHOSTADDR PGHOST PGPASSWORD PGSERVICE PGOPTIONS ANTHROPIC_API_KEY \
      RUST_LOG foo LD_PRELOAD SPAWN_CONTROLLER_PIN_PID CREDENTIALS_DIRECTORY; do
      if grep -q "^$m_k=" "$m/exec-env.txt"; then
        r11f_bad "M R14 hostile key reached the --exec child env: $m_k"
        m_bad=1
      fi
    done
    for m_line in '^SPAWN_OTHER_VAR=keep-me$' '^PGPASSFILE=/tmp/pgpass$' '^PGPORT=56458$' \
      '^PGUSER=pguser$' '^PGDATABASE=pgdb$' '^SPAWN_DATABASE_URL=postgres://test/db$'; do
      if ! grep -q "$m_line" "$m/exec-env.txt"; then
        r11f_bad "M R14 allowlisted child env line missing/wrong: $m_line"
        m_bad=1
      fi
    done
    # PATH is inherited by design; the file's hostile value must not override it.
    if grep -q '^PATH=' "$m/exec-env.txt" && grep -q '/tmp/evil-bin' "$m/exec-env.txt"; then
      r11f_bad "M R14 file PATH=/tmp/evil-bin overrode the inherited child PATH"
      m_bad=1
    fi
    if [ "$m_bad" -eq 0 ]; then
      r11f_ok "M R14 --exec child env has exactly the allowlisted file pairs; all hostile keys absent; inherited PATH clean"
    fi
  fi
fi
# no_proxy is a valid grammar key but NOT in the R14 allowlist: filtered from
# both the dump stream and the exec child (parent vars unset first).
printf '%s\n' 'no_proxy=127.0.0.1' "SPAWN_DATABASE_URL='postgres://test/db'" >"$m/proxy-exec.env"; chmod 600 "$m/proxy-exec.env"
unset no_proxy NO_PROXY
m_prc=0
checked_env_python --dump "$m/proxy-exec.env" >"$m/proxy.dump" 2>/dev/null || m_prc=$?
if [ "$m_prc" -ne 0 ] || grep -qF 'no_proxy' "$m/proxy.dump" || grep -qF '127.0.0.1' "$m/proxy.dump"; then
  r11f_bad "M R14 no_proxy dump rc=$m_prc but the filtered key/value reached the stream"
else
  r11f_ok "M R14 no_proxy=127.0.0.1 filtered out of the --dump stream by the positive policy"
fi
m_perc=0
m_pxout=$(checked_env_python --exec "$m/proxy-exec.env" -- sh -c 'printf "%s" "${no_proxy-<unset>}"' 2>"$m/proxy-err") || m_perc=$?
if [ "$m_perc" -ne 0 ] || [ "$m_pxout" != "<unset>" ]; then
  r11f_bad "M R14 no_proxy --exec child rc=$m_perc out=[$m_pxout] (want <unset>)"
else
  r11f_ok "M R14 no_proxy never reaches the --exec child (child sees <unset>)"
fi

# --- N (R14 P1-3/P1-4): Rust-parity credential dir resolves the DB source,
# and CREDENTIALS_DIRECTORY is consumed by the resolver but NEVER emitted,
# exported by the loader, or present in the --exec child environment. -------
n="$work/n-cred-dir"; mkdir -p "$n/creds" "$n/live"
n_secret='postgres://r14cred:pw@127.0.0.1:56458/r14author'
printf '%s' "$n_secret" >"$n/creds/spawn.database-url"; chmod 600 "$n/creds/spawn.database-url"
printf '%s\n' "SPAWN_DATABASE_URL='postgres://decoy:decoy@127.0.0.1:1/decoy'" "CREDENTIALS_DIRECTORY=$n/creds" >"$n/live/spawn.env"
chmod 600 "$n/live/spawn.env"
# Inherited caller DB/cred environment must be scrubbed by --exec.
export SPAWN_DATABASE_URL='postgres://inherited:inh@127.0.0.1:1/inherited'
export CREDENTIALS_DIRECTORY=/nonexistent/r14-inherited
n_drc=0
checked_env_python --dump "$n/live/spawn.env" >"$n/dump.bin" 2>"$n/dump.err" || n_drc=$?
if [ "$n_drc" -ne 0 ] || ! grep -qF "$n_secret" "$n/dump.bin" || grep -qF decoy "$n/dump.bin" || grep -qF inherited "$n/dump.bin" || grep -qF "$n/creds" "$n/dump.bin" || grep -qF CREDENTIALS_DIRECTORY "$n/dump.bin"; then
  r11f_bad "N R14 credential --dump rc=$n_drc (secret/decoy/inherited/cred-dir checks failed)"
else
  r11f_ok "N R14 0600 spawn.database-url overrides decoy in --dump; inherited source, the cred dir path and the CREDENTIALS_DIRECTORY key are all absent from the stream"
fi
n_erc=0
n_exec_out=$(checked_env_python --exec "$n/live/spawn.env" -- sh -c 'printf "%s|%s" "$SPAWN_DATABASE_URL" "${CREDENTIALS_DIRECTORY-<none>}"' 2>"$n/exec.err") || n_erc=$?
if [ "$n_erc" -ne 0 ] || [ "$n_exec_out" != "$n_secret|<none>" ]; then
  r11f_bad "N R14 credential --exec rc=$n_erc out=[$n_exec_out] (want $n_secret|<none>)"
else
  r11f_ok "N R14 --exec child receives the credential secret and CREDENTIALS_DIRECTORY is unset in the child (decoy + inherited scrubbed)"
fi
# The authoritative bash loader consumes the same overridden dump stream:
# it exports the resolved URL but must NOT export CREDENTIALS_DIRECTORY.
unset SPAWN_DATABASE_URL CREDENTIALS_DIRECTORY
n_lrc=0
load_checked_env_file "$n/live/spawn.env" >/dev/null 2>"$n/load.err" || n_lrc=$?
if [ "$n_lrc" -ne 0 ] || [ "${SPAWN_DATABASE_URL-}" != "$n_secret" ] || [ -n "${CREDENTIALS_DIRECTORY-}" ]; then
  r11f_bad "N R14 loader rc=$n_lrc SPAWN_DATABASE_URL=[${SPAWN_DATABASE_URL-<unset>}] CREDENTIALS_DIRECTORY=[${CREDENTIALS_DIRECTORY-<unset>}]"
else
  r11f_ok "N R14 load_checked_env_file exports the credential-resolved URL and leaves CREDENTIALS_DIRECTORY unset (no re-resolution surface)"
fi
unset SPAWN_DATABASE_URL CREDENTIALS_DIRECTORY

# --- O (R13 P1-4): spawn_env_failed=1 latch -> helper returns 1, no child --
o="$work/o-failed-latch"; mkdir -p "$o/live"; o_csent="$o/child-ran"; rm -f "$o_csent"
printf '%s\n' 'R13_O_MARK=valid-file' "SPAWN_DATABASE_URL='postgres://test/db'" >"$o/live/spawn.env"; chmod 600 "$o/live/spawn.env"
live="$o/live"; spawn_env_loaded=0; spawn_env_failed=1
R13_O_SENTINEL="$o_csent"; export R13_O_SENTINEL
o_t0=$(r13_ms); o_rc=0
run_with_spawn_env sh -c 'touch "$R13_O_SENTINEL"' >/dev/null 2>&1 || o_rc=$?
o_dt=$(( $(r13_ms) - o_t0 ))
unset R13_O_SENTINEL; spawn_env_failed=0
if [ "$o_rc" -ne 1 ] || [ -e "$o_csent" ] || [ "$o_dt" -ge 1000 ]; then
  r11f_bad "O P1-4 failed latch: rc=$o_rc (want 1) ${o_dt}ms sentinel=$([ -e "$o_csent" ] && echo yes || echo no)"
else
  r11f_ok "O P1-4 spawn_env_failed=1: run_with_spawn_env returns 1 in ${o_dt}ms without a child despite a valid file"
fi

# --- P (R13 P2-1): four bad credential forms fail --dump AND --exec --------
for p_form in symlink mode644 empty multiline; do
  p="$work/p-cred-$p_form"; mkdir -p "$p/creds"
  case "$p_form" in
    symlink)
      printf '%s' 'postgres://good/x' >"$p/creds/real.url"; chmod 600 "$p/creds/real.url"
      ln -s real.url "$p/creds/spawn.database-url" ;;
    mode644)
      printf '%s' 'postgres://good/x' >"$p/creds/spawn.database-url"; chmod 644 "$p/creds/spawn.database-url" ;;
    empty)
      : >"$p/creds/spawn.database-url"; chmod 600 "$p/creds/spawn.database-url" ;;
    multiline)
      printf 'postgres://good/x\nEXTRA\n' >"$p/creds/spawn.database-url"; chmod 600 "$p/creds/spawn.database-url" ;;
  esac
  printf '%s\n' "CREDENTIALS_DIRECTORY=$p/creds" >"$p/env"; chmod 600 "$p/env"
  p_drc=0; checked_env_python --dump "$p/env" >/dev/null 2>&1 || p_drc=$?
  p_sent="$p/sentinel"; rm -f "$p_sent"
  p_erc=0
  checked_env_python --exec "$p/env" -- sh -c 'touch "$1"' _ "$p_sent" >/dev/null 2>&1 || p_erc=$?
  if [ "$p_drc" -eq 0 ] || [ "$p_erc" -eq 0 ] || [ -e "$p_sent" ]; then
    r11f_bad "P P2-1 cred form $p_form: dump rc=$p_drc exec rc=$p_erc sentinel=$([ -e "$p_sent" ] && echo yes || echo no)"
  else
    r11f_ok "P P2-1 credential $p_form rejected by --dump (rc=$p_drc) and --exec (rc=$p_erc), child absent"
  fi
done

# --- Q (R13 P2-2): U+2003 EM SPACE rejected identically by both gates -----
q="$work/q-emspace"; mkdir -p "$q/live"
printf 'R13_EM=foo\342\200\203bar\n' >"$q/live/spawn.env"; chmod 600 "$q/live/spawn.env"
q_engine_msg="$q/engine.msg"
checked_env_python --check "$q/live/spawn.env" >"$q_engine_msg" 2>&1 || true
q_check_out=""
q_check_rc=0
q_check_out=$(check_env_file "$q/live/spawn.env" 2>&1) || q_check_rc=$?
q_load_rc=0
unset R13_EM
load_checked_env_file "$q/live/spawn.env" >/dev/null 2>&1 || q_load_rc=$?
if [ "$q_check_rc" -eq 0 ] || [ "$q_load_rc" -eq 0 ]; then
  r11f_bad "Q P2-2 U+2003 accepted: check_env_file rc=$q_check_rc load rc=$q_load_rc"
elif ! grep -qF "$q/live/spawn.env:1: an unquoted value with whitespace" "$q_engine_msg"; then
  r11f_bad "Q P2-2 engine message lacks exact file:line:why: $(cat "$q_engine_msg")"
elif ! grep -qF "$q/live/spawn.env:1: an unquoted value with whitespace" <<<"$q_check_out"; then
  r11f_bad "Q P2-2 check_env_file die did not carry the identical engine why: $q_check_out"
elif { grep -qF 'R13_EM' "$q_engine_msg" || grep -qF 'R13_EM' <<<"$q_check_out"; }; then
  r11f_bad "Q P2-2 diagnostic leaked the assignment key"
elif [ -n "${R13_EM-}" ]; then
  r11f_bad "Q P2-2 loader exported R13_EM despite rejection"
else
  r11f_ok "Q P2-2 U+2003 EM SPACE: check_env_file + load both reject with the identical why, no key leak, zero export"
fi

if [ "$r11f_fail" -ne 0 ]; then
  echo "r13-selftest: FAILURES above ($r11f_fail), assertions run=$r11f_n"
  exit 1
fi
echo "r13-selftest: all $r11f_n R10/R13/R14 loader/helper teeth passed (A-J R12 matrix; K-Q R13 closure; H/I/L/M/N R14 positive-allowlist contract flips)"
R10SELF
check "R14 behavioral (R10SELF updated): extracted unified checked_env_python + check_env_file + read_env_var_from_file + load_checked_env_file + run_with_spawn_env matrix under set +e (A-J R12 latch/grammar/FIFO; K P1-3/P1-5 FIFO x4 with R14 reader rc1; L R14 allowlist filter + attribute preflight SECONDS/-i/r-space; M R14 hostile filter matrix + no_proxy; N R14 credential override with CREDENTIALS_DIRECTORY non-export; O failed latch; P bad cred x4; Q U+2003 parity)" \
  bash "$r5_tmpd/r10-selftest.sh" "$r5_tmpd/r10-work" "$r5_tmpd/r10-run-env.fn" "$r5_tmpd/r11-load-env.fn" "$r5_tmpd/r12-check-env-python.fn" "$r5_tmpd/r10-check-env.fn" "$r5_tmpd/r8-read.fn"


# --- R14 standalone behavioral suite (R14-1..R14-9, 153 teeth) -------------
# The validated suite body is embedded verbatim in the quoted R14SELF heredoc
# below and runs against the SAME extracted real function bodies as the pins.
r5_func_body deploy_with_db "$r5_tmpd/r14-dbexec.fn"
awk '/R14-P1-6-SCRUB-BEGIN/{flag=1;next} /R14-P1-6-SCRUB-END/{flag=0;next} flag' "$r10_deploy" > "$r5_tmpd/r14-scrub.fn"
cat > "$r5_tmpd/r14-selftest.sh" <<'R14SELF'
#!/bin/bash
# R14 teeth — permanent closure of Mac24 Codex High CR R13 (parent f3aa1cb6).
# Covers all nine contract groups against the EXTRACTED REAL function bodies
# from deploy/deploy.sh (same extraction the static gate uses):
#   R14-1 P1-1 positive SPAWN_ allowlist through the REAL loader + dump
#         token key-set/secret scan + --exec child env scrub + declare -i
#         zero-partial refusal in a child.
#   R14-2 P1-2 mode_check guard messages (missing/FIFO/nul/utf8/too_large/
#         boundary/unreadable) + check_env_file rc+message capture + silent
#         stub fallback naming the exit code.
#   R14-3 P1-3 read_env_var_from_file three-NUL-token protocol over the
#         dynamic FD: found/found-empty/absent rc0, missing rc3, FIFO/NUL
#         rc1 with sub-second return.
#   R14-4 P1-3 required validator caller appends the exact die suffix on
#         missing/FIFO/chmod000; positive 7200/86400; 86401 bound die.
#   R14-5 P1-4/P1-5 credential override resolves A; mid-build swap to B is
#         seen by a fresh dump but the long-lived startup shell and its
#         deploy_with_db child keep the ONE resolution A.
#   R14-6 P1-5 blank/empty/omitted URL -> dump/exec/deploy_with_db rc1 and
#         the recorder/client never execs.
#   R14-7 P1-6 the marker-extracted startup scrub loop: readonly PGHOSTADDR
#         latches spawn_env_failed=1 + exact die message and survives while
#         every other target is unset; the positive path scrubs every PG*
#         prefix name plus the three DB/credential/drain keys.
#   R14-8 P1-7 --db-exec matrix with an argv/env recorder: encoded key,
#         double password last-wins, # and + verbatim, conninfo escaped
#         quote round-trip + re-quoted clean conninfo, userinfo decode,
#         no-password PGPASSWORD pop; four fail-closed inputs; bad dispatch
#         rc2.
#   R14-9 P2-1 nested CR strip (bare CR rejected, CRLF stripped exactly) +
#         P2-2 loader producer-wait/read-ok/tampered-_lce_i stub streams.
set -u
set +e
work=${1:?usage: r14-selftest.sh <work> <py.fn> <load.fn> <check.fn> <read.fn> <dbexec.fn> <scrub.fn> <trim.fn> <validate.fn>}
pyfn=${2:?}
loadfn=${3:?}
checkfn=${4:?}
readfn=${5:?}
dbexecfn=${6:?}
scrubfn=${7:?}
trimfn=${8:?}
validatefn=${9:?}
# shellcheck disable=SC1090
. "$pyfn"
# shellcheck disable=SC1090
. "$loadfn"
# shellcheck disable=SC1090
. "$checkfn"
# shellcheck disable=SC1090
. "$readfn"
# shellcheck disable=SC1090
. "$dbexecfn"
# shellcheck disable=SC1090
. "$trimfn"
# shellcheck disable=SC1090
. "$validatefn"
missions=r14-missions
die() { printf 'r14-die: %s\n' "$*" >&2; return 1; }
r14_fail=0
r14_n=0
r14_ok() { r14_n=$((r14_n + 1)); printf 'r14-selftest ok %03d: %s\n' "$r14_n" "$1"; }
r14_bad() { r14_fail=$((r14_fail + 1)); printf 'r14-selftest FAIL: %s\n' "$1"; }
r14_eq() {
  if [ "$1" = "$2" ]; then r14_ok "$3"; else r14_bad "$3 (expected [$1] got [$2])"; fi
}
r14_ms() { date +%s%3N; }
r14_val_of() { local __k=$1; eval 'printf "%s" "${'"$__k"'-}"'; }
r14_py_run() { # <label> <pyfile> [args...]
  local label=$1 py=$2
  shift 2
  local out rc=0
  out=$(python3 -I "$py" "$@" 2>&1) || rc=$?
  if [ "$rc" -eq 0 ]; then r14_ok "$label"; else r14_bad "$label: $out"; fi
}
W=$work
mkdir -p "$W"
# Deterministic inherited environment: no PG/DB/credential/hostile names.
unset PGPASSWORD PGHOST PGHOSTADDR PGPORT PGUSER PGDATABASE PGPASSFILE PGOPTIONS PGSERVICE \
  SPAWN_DATABASE_URL DATABASE_URL CREDENTIALS_DIRECTORY SPAWN_INTEGRATE_DRAIN_SECS \
  POSIXLY_CORRECT BASH_ARGV0 BASH_XTRACEFD verdict_file \
  ANTHROPIC_API_KEY RUST_LOG LD_PRELOAD SPAWN_CONTROLLER_PIN_PID SPAWN_OTHER_VAR \
  SPAWN_OTHER R14_R R14_EMPTY 2>/dev/null || true

# --- shared argv/env recorder for the --db-exec matrix ---------------------
cat > "$W/r14rec" <<'R14REC'
#!/bin/bash
argvf=$R14_REC_ARGV
envf=$R14_REC_ENV
: > "$argvf"
printf '%s\000' "$0" >> "$argvf"
for a in "$@"; do printf '%s\000' "$a" >> "$argvf"; done
{
  printf 'PGPASSWORD=%s\n' "${PGPASSWORD-<unset>}"
  printf 'PGCONNECT_TIMEOUT=%s\n' "${PGCONNECT_TIMEOUT-<unset>}"
  printf 'PGHOST=%s\n' "${PGHOST-<unset>}"
  printf 'PGPORT=%s\n' "${PGPORT-<unset>}"
} > "$envf"
exit 0
R14REC
chmod 755 "$W/r14rec"
export R14_REC_ARGV="$W/rec.argv" R14_REC_ENV="$W/rec.env"

cat > "$W/r14-dbparse.py" <<'R14PYDB'
import sys
argvf, envf, clean, passwd, timeout = sys.argv[1:6]
forbidden = sys.argv[6:]
raw = open(argvf, "rb").read()
toks = raw.split(b"\0")
assert toks and toks[-1] == b"", "argv NUL stream must end with NUL"
argv = [t.decode("utf-8", "surrogateescape") for t in toks[:-1]]
assert argv[0].endswith("/r14rec"), argv[0]
assert argv[1:5] == ["psql", "-XAtq", "-c", "select 1"], argv
assert argv[-3:] == ["-w", "-d", clean], argv[-3:]
for s in forbidden:
    assert s.encode("utf-8") not in raw, ("forbidden bytes in argv", s)
env = {}
for line in open(envf, encoding="utf-8"):
    line = line.rstrip("\n")
    if "=" in line:
        k, v = line.split("=", 1)
        env[k] = v
assert env.get("PGCONNECT_TIMEOUT") == timeout, env
if passwd == "<unset>":
    assert env.get("PGPASSWORD", "<unset>") == "<unset>", env
else:
    assert env.get("PGPASSWORD") == passwd, env
print("db-exec argv/env contract OK (clean=%s)" % clean)
R14PYDB

# --- stub child: silent validator rc3 + crafted dump streams ---------------
cat > "$W/r14-stub-child.sh" <<'R14STUB'
#!/bin/bash
set -u
pyfn=$1
loadfn=$2
checkfn=$3
w=$4
mode=$5
# shellcheck disable=SC1090
. "$pyfn"
# shellcheck disable=SC1090
. "$loadfn"
# shellcheck disable=SC1090
. "$checkfn"
missions=r14-stub-missions
die() { printf 'R14-STUB-DIE: %s\n' "$*" >&2; exit 9; }
case "$mode" in
  check-silent)
    checked_env_python() { return 3; }
    check_env_file "$w/no-such.env"
    echo "R14-STUB-CHECK-RETURNED"
    ;;
  dump-complete7)
    checked_env_python() {
      if [ "$1" = "--dump" ]; then printf '1\0SPAWN_R14_STUB\0stubval\0END\0'; fi
      return 7
    }
    lrc=0
    load_checked_env_file "$w/stub.env" >/dev/null 2>&1 || lrc=$?
    echo "LOAD_RC=$lrc"
    echo "KEY=[${SPAWN_R14_STUB-<unset>}]"
    ;;
  dump-truncated)
    checked_env_python() {
      if [ "$1" = "--dump" ]; then printf '2\0SPAWN_R14_A\0av\0'; fi
      return 0
    }
    lrc=0
    load_checked_env_file "$w/stub.env" >/dev/null 2>&1 || lrc=$?
    echo "LOAD_RC=$lrc"
    echo "KEY_A=[${SPAWN_R14_A-<unset>}]"
    ;;
  dump-tamper-lce)
    checked_env_python() {
      if [ "$1" = "--dump" ]; then printf '1\0_lce_i\0999\0END\0'; fi
      return 0
    }
    lrc=0
    load_checked_env_file "$w/stub.env" >/dev/null 2>&1 || lrc=$?
    echo "LOAD_RC=$lrc"
    echo "LCE_I=[${_lce_i-<unset>}]"
    ;;
  *) echo "unknown stub mode $mode" >&2; exit 2 ;;
esac
R14STUB
chmod 755 "$W/r14-stub-child.sh"

# --- validator required-caller child (exiting die, code 9) -----------------
cat > "$W/r14-vchild.sh" <<'R14VCHILD'
#!/bin/bash
set -u
pyfn=$1
trimfn=$2
readfn=$3
validatefn=$4
vfile=$5
# shellcheck disable=SC1090
. "$pyfn"
# shellcheck disable=SC1090
. "$trimfn"
# shellcheck disable=SC1090
. "$readfn"
# shellcheck disable=SC1090
. "$validatefn"
die() { printf 'R14-VCHILD-DIE: %s\n' "$*" >&2; exit 9; }
live=$(dirname "$vfile")
persisted_integrate_drain_set=
persisted_integrate_drain_val=
validate_persisted_integrate_drain_secs
echo "VCHILD_RC=$?"
R14VCHILD
chmod 755 "$W/r14-vchild.sh"

# --- scrub-loop child (stub die returns so STATE lines still print) --------
cat > "$W/r14-scrub-child.sh" <<'R14SCRUB'
#!/bin/bash
set -u
scrubfn=$1
mode=$2
w=$3
die() { printf 'R14-SCRUB-DIE: %s\n' "$*" >&2; return 1; }
live="$w/live"
mkdir -p "$live"
if [ "$mode" = ro ]; then
  declare -r PGHOSTADDR=r14-ro-addr
  export PGHOSTADDR PGSERVICE=r14-svc PGPORT=56458 PGUSER=r14user \
    SPAWN_DATABASE_URL='postgres://old/db' DATABASE_URL='postgres://old2/db' \
    CREDENTIALS_DIRECTORY="$w/cred" SPAWN_INTEGRATE_DRAIN_SECS=123
else
  export PGHOSTADDR=10.0.0.99 PGSERVICE=r14-svc PGPORT=56458 PGUSER=r14user \
    PGPASSWORD=secretpg PGOPTIONS='-c x' PGPASSFILE=/tmp/pgpass
  export SPAWN_DATABASE_URL='postgres://old/db' DATABASE_URL='postgres://old2/db' \
    CREDENTIALS_DIRECTORY="$w/cred" SPAWN_INTEGRATE_DRAIN_SECS=123
fi
spawn_env_failed=0
# shellcheck disable=SC1090
. "$scrubfn"
r14s_state() { local k=$1 v; eval 'v=${'"$k"'-<unset>}'; printf 'STATE %s=%s\n' "$k" "$v"; }
for k in PGHOSTADDR PGSERVICE PGPORT PGUSER PGPASSWORD PGOPTIONS PGPASSFILE \
         SPAWN_DATABASE_URL DATABASE_URL CREDENTIALS_DIRECTORY SPAWN_INTEGRATE_DRAIN_SECS; do
  r14s_state "$k"
done
printf 'STATE spawn_env_failed=%s\n' "${spawn_env_failed-0}"
R14SCRUB
chmod 755 "$W/r14-scrub-child.sh"

# === R14-1: positive allowlist through the REAL loader + engine =============
r1="$W/r14-1"
mkdir -p "$r1"
cat > "$r1/hostile.env" <<'R14HOSTILE'
POSIXLY_CORRECT=1
BASH_ARGV0=evil
BASH_XTRACEFD=9
PATH=/tmp/evil-bin
verdict_file=/tmp/evil-verdict
SECONDS=abc
UID=0
PGHOSTADDR=10.0.0.99
PGHOST=10.0.0.1
PGPASSWORD=secretpg
PGSERVICE=evilsvc
PGOPTIONS='-c x'
ANTHROPIC_API_KEY=sk-test-secret
RUST_LOG=debug
foo=bar
LD_PRELOAD=/tmp/x.so
SPAWN_OTHER_VAR=keep-me
PGPASSFILE=/tmp/pgpass
PGPORT=56458
PGUSER=pguser
PGDATABASE=pgdb
SPAWN_DATABASE_URL='postgres://u:pw@127.0.0.1:56458/db'
SPAWN_CONTROLLER_PIN_PID=12345
R14HOSTILE
chmod 600 "$r1/hostile.env"
unset POSIXLY_CORRECT BASH_ARGV0 BASH_XTRACEFD verdict_file PGHOSTADDR PGHOST \
  PGPASSWORD PGSERVICE PGOPTIONS ANTHROPIC_API_KEY RUST_LOG foo LD_PRELOAD \
  SPAWN_CONTROLLER_PIN_PID PGPASSFILE PGPORT PGUSER PGDATABASE SPAWN_DATABASE_URL \
  SPAWN_OTHER_VAR 2>/dev/null || true
r1_lrc=0
load_checked_env_file "$r1/hostile.env" >"$r1/load.out" 2>"$r1/load.err" || r1_lrc=$?
r14_eq 0 "$r1_lrc" "R14-1 real loader accepts the hostile-but-valid file and filters to the allowlist"
r14_eq 'keep-me' "${SPAWN_OTHER_VAR-}" "R14-1 loader exports SPAWN_OTHER_VAR"
r14_eq '/tmp/pgpass' "${PGPASSFILE-}" "R14-1 loader exports PGPASSFILE"
r14_eq '56458' "${PGPORT-}" "R14-1 loader exports PGPORT"
r14_eq 'pguser' "${PGUSER-}" "R14-1 loader exports PGUSER"
r14_eq 'pgdb' "${PGDATABASE-}" "R14-1 loader exports PGDATABASE"
r14_eq 'postgres://u:pw@127.0.0.1:56458/db' "${SPAWN_DATABASE_URL-}" "R14-1 loader exports the file DB URL"
for k in POSIXLY_CORRECT BASH_ARGV0 BASH_XTRACEFD verdict_file PGHOSTADDR PGHOST \
  PGPASSWORD PGSERVICE PGOPTIONS ANTHROPIC_API_KEY RUST_LOG foo LD_PRELOAD \
  SPAWN_CONTROLLER_PIN_PID; do
  leak=$(r14_val_of "$k")
  if [ -n "$leak" ]; then r14_bad "R14-1 hostile key $k leaked into the loader shell (value=$leak)"; else r14_ok "R14-1 hostile key $k never exported"; fi
done
if [ "$UID" = "0" ]; then r14_bad "R14-1 shell UID was overridden by the file"; else r14_ok "R14-1 shell UID untouched ($UID)"; fi
if [[ "$SECONDS" =~ ^[0-9]+$ ]]; then r14_ok "R14-1 SECONDS remains the shell numeric clock"; else r14_bad "R14-1 SECONDS corrupted: [$SECONDS]"; fi
checked_env_python --dump "$r1/hostile.env" > "$r1/dump.bin" 2>"$r1/dump.err"
r1_drc=$?
r14_eq 0 "$r1_drc" "R14-1 --dump hostile matrix rc0"
if python3 -I - "$r1/dump.bin" <<'R14PY'
import sys
data = open(sys.argv[1], "rb").read()
toks = data.split(b"\0")
assert toks[-2] == b"END", toks[-4:]
n = int(toks[0])
pairs = []
i = 1
for _ in range(n):
    pairs.append((toks[i].decode(), toks[i + 1].decode()))
    i += 2
assert toks[i] == b"END"
keys = [k for k, v in pairs]
assert keys == ["SPAWN_OTHER_VAR", "PGPASSFILE", "PGPORT", "PGUSER", "PGDATABASE", "SPAWN_DATABASE_URL"], keys
d = dict(pairs)
assert d["SPAWN_DATABASE_URL"] == "postgres://u:pw@127.0.0.1:56458/db"
blob = data.decode("utf-8", "replace")
for secret in ("sk-test-secret", "secretpg", "/tmp/evil-bin", "10.0.0.99",
               "/tmp/evil-verdict", "evil", "/tmp/x.so", "debug"):
    assert secret not in blob, ("leaked", secret)
print("hostile dump keys/values/secret-scan OK")
R14PY
then r14_ok "R14-1 dump stream has exactly the six allowlisted pairs in order with no hostile bytes"
else r14_bad "R14-1 dump python assertions failed"; fi
checked_env_python --exec "$r1/hostile.env" -- env > "$r1/exec-env.txt" 2>"$r1/exec.err"
r1_erc=$?
r14_eq 0 "$r1_erc" "R14-1 --exec hostile matrix rc0"
for k in POSIXLY_CORRECT BASH_ARGV0 BASH_XTRACEFD verdict_file PGHOSTADDR PGHOST \
  PGPASSWORD PGSERVICE PGOPTIONS ANTHROPIC_API_KEY RUST_LOG foo LD_PRELOAD \
  SPAWN_CONTROLLER_PIN_PID CREDENTIALS_DIRECTORY; do
  if grep -q "^$k=" "$r1/exec-env.txt"; then r14_bad "R14-1 exec child env leaks $k"; else r14_ok "R14-1 exec child env has no $k"; fi
done
grep -q '^SPAWN_OTHER_VAR=keep-me$' "$r1/exec-env.txt" && r14_ok "R14-1 exec child gets SPAWN_OTHER_VAR=keep-me" || r14_bad "R14-1 exec missing SPAWN_OTHER_VAR"
grep -q '^PGPORT=56458$' "$r1/exec-env.txt" && r14_ok "R14-1 exec child gets file PGPORT" || r14_bad "R14-1 exec PGPORT wrong"
if grep -q '^PATH=' "$r1/exec-env.txt" && ! grep -q '/tmp/evil-bin' "$r1/exec-env.txt"; then
  r14_ok "R14-1 exec child keeps the real PATH with no /tmp/evil-bin"
else
  r14_bad "R14-1 exec PATH wrong or contains /tmp/evil-bin"
fi
if grep -q '^UID=0$' "$r1/exec-env.txt" || grep -q '^SECONDS=abc$' "$r1/exec-env.txt"; then
  r14_bad "R14-1 exec child inherited the file's UID=0/SECONDS=abc"
else
  r14_ok "R14-1 exec child has no file-forged UID/SECONDS values"
fi
cat > "$r1/int.env" <<'R14INT'
SPAWN_R14_INT=7
SPAWN_DATABASE_URL='postgres://test/db'
R14INT
chmod 600 "$r1/int.env"
r1_int_out=$(bash -c '
  set -u
  pyfn=$1; loadfn=$2; f=$3
  . "$pyfn"
  . "$loadfn"
  die() { return 1; }
  declare -i SPAWN_R14_INT=42
  unset SPAWN_DATABASE_URL
  rc=0
  load_checked_env_file "$f" >/dev/null 2>&1 || rc=$?
  printf "RC=%s INT=%s DB=[%s]\n" "$rc" "${SPAWN_R14_INT}" "${SPAWN_DATABASE_URL-<unset>}"
' _ "$pyfn" "$loadfn" "$r1/int.env")
r14_eq 'RC=1 INT=42 DB=[<unset>]' "$r1_int_out" "R14-1 declare -i caller refuses the file key with zero partial export"
unset SPAWN_OTHER_VAR PGPASSFILE PGPORT PGUSER PGDATABASE SPAWN_DATABASE_URL 2>/dev/null || true

# === R14-2: mode_check messages + check_env_file capture ====================
r2="$W/r14-2"
mkdir -p "$r2"
r14_mc() {
  local f=$1 exp=$2 label=$3 out="$r2/mc.out" rc=0
  checked_env_python --check "$f" >"$out" 2>&1 || rc=$?
  if [ "$rc" -eq 1 ] && grep -qF "$exp" "$out"; then r14_ok "$label"; else r14_bad "$label rc=$rc out=$(cat "$out" 2>/dev/null)"; fi
}
r14_mc "$r2/missing.env" "no $r2/missing.env" "R14-2 missing -> 'no <path>' rc1"
mkfifo "$r2/fifo.env"
r14_mc "$r2/fifo.env" "$r2/fifo.env is not a regular file" "R14-2 FIFO -> 'is not a regular file' rc1"
printf 'A=1\0' > "$r2/nul.env"
r14_mc "$r2/nul.env" "cannot be validated (nul)" "R14-2 NUL -> (nul) rc1"
printf 'A=\xff\xfe\n' > "$r2/utf8.env"
r14_mc "$r2/utf8.env" "cannot be validated (utf8)" "R14-2 invalid UTF-8 -> (utf8) rc1"
python3 -I -c "open('$r2/big.env','wb').write(b'A='+b'x'*(1024*1024+1))"
r14_mc "$r2/big.env" "cannot be validated (too_large)" "R14-2 >1MiB -> (too_large) rc1"
printf 'A=1\vB=2\n' > "$r2/bound.env"
r14_mc "$r2/bound.env" "cannot be validated (boundary)" "R14-2 VT split-boundary -> (boundary) rc1"
printf 'A=1\n' > "$r2/noread.env"
chmod 000 "$r2/noread.env"
if [ "$(id -u)" -eq 0 ]; then
  r14_ok "R14-2 chmod000 unreadable tooth skipped under root"
else
  r14_mc "$r2/noread.env" "cannot be validated (unreadable)" "R14-2 chmod000 -> (unreadable) rc1"
fi
chmod u+rw "$r2/noread.env"
r2_cef_err="$r2/cef.err"
r2_cef_out="$r2/cef.out"
r2_cef_rc=0
check_env_file "$r2/does-not-exist.env" >"$r2_cef_out" 2>"$r2_cef_err" || r2_cef_rc=$?
r14_eq 1 "$r2_cef_rc" "R14-2 check_env_file missing dies through the stub with rc1"
grep -qF "r14-die: no $r2/does-not-exist.env." "$r2_cef_err" \
  && r14_ok "R14-2 wrapper forwards the engine 'no <path>' message" \
  || r14_bad "R14-2 wrapper stderr: $(cat "$r2_cef_err")"
grep -qF "owner's hold on r14-missions stays held" "$r2_cef_err" \
  && r14_ok "R14-2 wrapper appends the owner-hold sentence" \
  || r14_bad "R14-2 hold sentence missing"
r2_stub_out="$r2/stub.out"
r2_stub_err="$r2/stub.err"
r2_stub_rc=0
timeout 5 bash "$W/r14-stub-child.sh" "$pyfn" "$loadfn" "$checkfn" "$r2" check-silent \
  >"$r2_stub_out" 2>"$r2_stub_err" || r2_stub_rc=$?
r14_eq 9 "$r2_stub_rc" "R14-2 silent validator stub -> fallback die exits 9"
grep -qF "R14-STUB-DIE: could not validate $r2/no-such.env (validator exited 3)." "$r2_stub_err" \
  && r14_ok "R14-2 fallback names the captured rc=3 when the validator is silent" \
  || r14_bad "R14-2 silent-stub stderr: $(cat "$r2_stub_err")"

# === R14-3: reader three-token protocol over dynamic FD ====================
r3="$W/r14-3"
mkdir -p "$r3"
printf 'R14_R=hello world\n' > "$r3/good.env"
chmod 600 "$r3/good.env"
printf 'R14_EMPTY=\n' > "$r3/empty.env"
chmod 600 "$r3/empty.env"
checked_env_python --get "$r3/good.env" R14_R > "$r3/found.bin" 2>/dev/null
printf 'found\000hello world\000END\000' > "$r3/found.expected"
cmp -s "$r3/found.bin" "$r3/found.expected" \
  && r14_ok "R14-3 engine --get found emits exact found/value/END NUL tokens" \
  || r14_bad "R14-3 found tokens: $(od -c "$r3/found.bin" | head -3)"
r3out=""
r3found=""
r3rc=0
read_env_var_from_file "$r3/good.env" R14_R r3out r3found || r3rc=$?
r14_eq 0 "$r3rc" "R14-3 reader found rc0"
r14_eq 'hello world' "$r3out" "R14-3 reader found value exact (space preserved)"
r14_eq '1' "$r3found" "R14-3 reader found_var=1"
r3out=""
r3found=""
r3rc=0
read_env_var_from_file "$r3/empty.env" R14_EMPTY r3out r3found || r3rc=$?
r14_eq 0 "$r3rc" "R14-3 reader empty-value key rc0"
r14_eq '' "$r3out" "R14-3 reader empty value"
r14_eq '1' "$r3found" "R14-3 reader empty assignment still found=1"
checked_env_python --get "$r3/good.env" NOPE > "$r3/absent.bin" 2>/dev/null
printf 'absent\000\000END\000' > "$r3/absent.expected"
cmp -s "$r3/absent.bin" "$r3/absent.expected" \
  && r14_ok "R14-3 engine --get absent emits absent/empty/END tokens rc0" \
  || r14_bad "R14-3 absent tokens wrong: $(od -c "$r3/absent.bin")"
r3out=""
r3found=""
r3rc=0
read_env_var_from_file "$r3/good.env" NOPE r3out r3found || r3rc=$?
r14_eq 0 "$r3rc" "R14-3 reader absent maps rc0"
r14_eq '' "$r3out" "R14-3 reader absent out empty"
r14_eq '0' "$r3found" "R14-3 reader absent found=0"
checked_env_python --get "$r3/missing.env" NOPE > "$r3/missing.bin" 2>/dev/null
r3mrc=$?
r14_eq 3 "$r3mrc" "R14-3 engine --get missing exits 3"
printf 'missing\000\000END\000' > "$r3/missing.expected"
cmp -s "$r3/missing.bin" "$r3/missing.expected" \
  && r14_ok "R14-3 engine --get missing emits missing/empty/END tokens" \
  || r14_bad "R14-3 missing tokens wrong: $(od -c "$r3/missing.bin")"
r3out=""
r3found=""
r3rc=0
read_env_var_from_file "$r3/missing.env" NOPE r3out r3found || r3rc=$?
r14_eq 3 "$r3rc" "R14-3 reader missing propagates rc3"
r14_eq '0' "$r3found" "R14-3 reader missing found=0"
mkfifo "$r3/fifo.env"
r3t0=$(r14_ms)
r3out=""
r3found=""
r3rc=0
read_env_var_from_file "$r3/fifo.env" X r3out r3found || r3rc=$?
r3t1=$(r14_ms)
r3dt=$((r3t1 - r3t0))
r14_eq 1 "$r3rc" "R14-3 reader FIFO maps silent guard failure to rc1"
r14_eq '0' "$r3found" "R14-3 reader FIFO found=0"
r14_eq '' "$r3out" "R14-3 reader FIFO out empty"
if [ "$r3dt" -lt 1000 ]; then r14_ok "R14-3 reader FIFO returns in ${r3dt}ms (<1000)"; else r14_bad "R14-3 reader FIFO took ${r3dt}ms"; fi
printf 'X=1\0Y=2\n' > "$r3/nul.env"
r3out=""
r3found=""
r3rc=0
read_env_var_from_file "$r3/nul.env" X r3out r3found || r3rc=$?
r14_eq 1 "$r3rc" "R14-3 reader NUL file maps rc1"

# === R14-4: validator required-caller die suffix + bound controls ===========
r4="$W/r14-4"
mkdir -p "$r4/fifo" "$r4/noread" "$r4/deleted" "$r4/ok7200" "$r4/ok86400" "$r4/bad86401"
mkfifo "$r4/fifo/spawn.env"
printf 'A=1\n' > "$r4/noread/spawn.env"
chmod 000 "$r4/noread/spawn.env"
printf 'SPAWN_INTEGRATE_DRAIN_SECS=7200\n' > "$r4/ok7200/spawn.env"
chmod 600 "$r4/ok7200/spawn.env"
printf 'SPAWN_INTEGRATE_DRAIN_SECS=86400\n' > "$r4/ok86400/spawn.env"
chmod 600 "$r4/ok86400/spawn.env"
printf 'SPAWN_INTEGRATE_DRAIN_SECS=86401\n' > "$r4/bad86401/spawn.env"
chmod 600 "$r4/bad86401/spawn.env"
r14_vc_die() {
  local label=$1 vf=$2 pat=$3 out="$r4/vc.out" err="$r4/vc.err" rc=0
  timeout 5 bash "$W/r14-vchild.sh" "$pyfn" "$trimfn" "$readfn" "$validatefn" "$vf" \
    >"$out" 2>"$err" || rc=$?
  if [ "$rc" -eq 9 ] && grep -qF "$pat" "$err"; then r14_ok "$label"; else
    r14_bad "$label rc=$rc want=9 pat=[$pat] err=$(cat "$err") out=$(cat "$out")"; fi
}
r14_vc_ok() {
  local label=$1 vf=$2 out="$r4/vc.out" err="$r4/vc.err" rc=0
  timeout 5 bash "$W/r14-vchild.sh" "$pyfn" "$trimfn" "$readfn" "$validatefn" "$vf" \
    >"$out" 2>"$err" || rc=$?
  if [ "$rc" -eq 0 ] && grep -qF 'VCHILD_RC=0' "$out"; then r14_ok "$label"; else
    r14_bad "$label rc=$rc out=$(cat "$out") err=$(cat "$err")"; fi
}
r14_vc_die "R14-4 validator on missing file dies with the exact required-caller suffix" \
  "$r4/deleted/spawn.env" \
  "R14-VCHILD-DIE: could not read SPAWN_INTEGRATE_DRAIN_SECS from $r4/deleted/spawn.env"
r14_vc_die "R14-4 validator on FIFO dies with the same suffix" \
  "$r4/fifo/spawn.env" \
  "R14-VCHILD-DIE: could not read SPAWN_INTEGRATE_DRAIN_SECS from $r4/fifo/spawn.env"
if [ "$(id -u)" -ne 0 ]; then
  r14_vc_die "R14-4 validator on chmod000 file dies with the same suffix" \
    "$r4/noread/spawn.env" \
    "R14-VCHILD-DIE: could not read SPAWN_INTEGRATE_DRAIN_SECS from $r4/noread/spawn.env"
  chmod u+rw "$r4/noread/spawn.env"
else
  r14_ok "R14-4 chmod000 validator tooth skipped under root"
fi
r14_vc_ok "R14-4 validator accepts SPAWN_INTEGRATE_DRAIN_SECS=7200" "$r4/ok7200/spawn.env"
r14_vc_ok "R14-4 validator accepts the upper bound 86400" "$r4/ok86400/spawn.env"
r14_vc_die "R14-4 validator rejects 86401 at the 1..86400 bound" \
  "$r4/bad86401/spawn.env" "outside the persisted integrator drain bound 1..86400"

# === R14-5: credential override + mid-build swap = one startup resolution ===
r5="$W/r14-5"
mkdir -p "$r5/credA" "$r5/credB"
printf 'postgres://r14a:pwA@127.0.0.1:56458/r14dbA' > "$r5/credA/spawn.database-url"
chmod 600 "$r5/credA/spawn.database-url"
printf 'postgres://r14b:pwB@127.0.0.1:56458/r14dbB' > "$r5/credB/spawn.database-url"
chmod 600 "$r5/credB/spawn.database-url"
cat > "$r5/live.env" <<R14R5A
CREDENTIALS_DIRECTORY=$r5/credA
SPAWN_DATABASE_URL=postgres://decoy:pwDecoy@127.0.0.1:56458/decoydb
SPAWN_OTHER_VAR=keep5
R14R5A
chmod 600 "$r5/live.env"
unset SPAWN_DATABASE_URL SPAWN_OTHER_VAR CREDENTIALS_DIRECTORY
r5_lrc=0
load_checked_env_file "$r5/live.env" >/dev/null 2>"$r5/load.err" || r5_lrc=$?
r14_eq 0 "$r5_lrc" "R14-5 first load resolves credential A through the real loader"
r14_eq 'postgres://r14a:pwA@127.0.0.1:56458/r14dbA' "${SPAWN_DATABASE_URL-}" "R14-5 loader exports secret A (decoy URL overridden)"
r14_eq '' "$(r14_val_of CREDENTIALS_DIRECTORY)" "R14-5 CREDENTIALS_DIRECTORY is never exported"
r14_eq 'keep5' "${SPAWN_OTHER_VAR-}" "R14-5 SPAWN_OTHER_VAR exported alongside the resolved URL"
checked_env_python --dump "$r5/live.env" > "$r5/dumpA.bin" 2>/dev/null
if python3 -I - "$r5/dumpA.bin" <<'R14PY'
import sys
t = open(sys.argv[1], "rb").read().split(b"\0")
p = {}
i = 1
n = int(t[0])
for _ in range(n):
    p[t[i].decode()] = t[i + 1].decode()
    i += 2
assert p["SPAWN_DATABASE_URL"] == "postgres://r14a:pwA@127.0.0.1:56458/r14dbA", p
assert "CREDENTIALS_DIRECTORY" not in p
print("dump A resolves cred A")
R14PY
then r14_ok "R14-5 fresh dump resolves A and omits CREDENTIALS_DIRECTORY"
else r14_bad "R14-5 dump A parse failed"; fi
cat > "$r5/live.env" <<R14R5B
CREDENTIALS_DIRECTORY=$r5/credB
SPAWN_DATABASE_URL=postgres://decoy:pwDecoy@127.0.0.1:56458/decoydb
SPAWN_OTHER_VAR=keep5
R14R5B
chmod 600 "$r5/live.env"
checked_env_python --dump "$r5/live.env" > "$r5/dumpB.bin" 2>/dev/null
if python3 -I - "$r5/dumpB.bin" <<'R14PY'
import sys
t = open(sys.argv[1], "rb").read().split(b"\0")
p = {}
i = 1
n = int(t[0])
for _ in range(n):
    p[t[i].decode()] = t[i + 1].decode()
    i += 2
assert p["SPAWN_DATABASE_URL"] == "postgres://r14b:pwB@127.0.0.1:56458/r14dbB", p
assert "CREDENTIALS_DIRECTORY" not in p
print("dump B resolves cred B")
R14PY
then r14_ok "R14-5 a NEW resolution after the mid-build swap sees B"
else r14_bad "R14-5 dump B parse failed"; fi
r14_eq 'postgres://r14a:pwA@127.0.0.1:56458/r14dbA' "${SPAWN_DATABASE_URL-}" "R14-5 the startup shell keeps the ONE resolution A after the mid-build swap"
rm -f "$W/rec.argv" "$W/rec.env"
r5_drc=0
deploy_with_db "$W/r14rec" psql -XAtq -c 'select 1' >"$r5/db.out" 2>"$r5/db.err" || r5_drc=$?
r14_eq 0 "$r5_drc" "R14-5 deploy_with_db runs the recorder against the startup URL A"
if [ -e "$W/rec.argv" ]; then
  r14_py_run "R14-5 DB child argv/env carries cleaned A + PGPASSWORD pwA and no B bytes" \
    "$W/r14-dbparse.py" "$W/rec.argv" "$W/rec.env" \
    'postgres://r14a@127.0.0.1:56458/r14dbA' 'pwA' '10' 'pwB' 'r14b' 'r14dbB'
else r14_bad "R14-5 recorder did not run"; fi
unset SPAWN_DATABASE_URL SPAWN_OTHER_VAR

# === R14-6: blank/omitted URL fails closed at every DB boundary ============
r6="$W/r14-6"
mkdir -p "$r6"
cat > "$r6/blank.env" <<'R14B6'
SPAWN_DATABASE_URL='   '
SPAWN_OTHER=ok
R14B6
cat > "$r6/empty.env" <<'R14E6'
SPAWN_DATABASE_URL=""
SPAWN_OTHER=ok
R14E6
cat > "$r6/nourl.env" <<'R14N6'
SPAWN_OTHER=ok
R14N6
chmod 600 "$r6/blank.env" "$r6/empty.env" "$r6/nourl.env"
for f in blank empty nourl; do
  rc=0
  checked_env_python --dump "$r6/$f.env" >/dev/null 2>&1 || rc=$?
  r14_eq 1 "$rc" "R14-6 $f URL -> --dump rc1 (resolver fail-closed)"
done
r6_sent="$r6/exec-ran"
rm -f "$r6_sent"
r6_rc=0
checked_env_python --exec "$r6/nourl.env" -- sh -c 'touch "$1"' _ "$r6_sent" >/dev/null 2>&1 || r6_rc=$?
r14_eq 1 "$r6_rc" "R14-6 omitted URL -> --exec rc1"
if [ ! -e "$r6_sent" ]; then r14_ok "R14-6 --exec child never ran without a resolvable URL"; else r14_bad "R14-6 exec child ran"; fi
unset SPAWN_DATABASE_URL
rm -f "$W/rec.argv"
r6_rc=0
deploy_with_db "$W/r14rec" psql >/dev/null 2>&1 || r6_rc=$?
r14_eq 1 "$r6_rc" "R14-6 deploy_with_db with unset SPAWN_DATABASE_URL rc1"
if [ ! -e "$W/rec.argv" ]; then r14_ok "R14-6 recorder not exec'd on unset URL"; else r14_bad "R14-6 recorder ran on unset URL"; fi
export SPAWN_DATABASE_URL='   '
rm -f "$W/rec.argv"
r6_rc=0
deploy_with_db "$W/r14rec" psql >/dev/null 2>&1 || r6_rc=$?
r14_eq 1 "$r6_rc" "R14-6 deploy_with_db with whitespace URL rc1"
if [ ! -e "$W/rec.argv" ]; then r14_ok "R14-6 recorder not exec'd on whitespace URL"; else r14_bad "R14-6 recorder ran on whitespace URL"; fi
unset SPAWN_DATABASE_URL

# === R14-7: marker-extracted startup scrub loop ============================
r7="$W/r14-7"
mkdir -p "$r7"
timeout 5 bash "$W/r14-scrub-child.sh" "$scrubfn" ro "$r7/ro" >"$r7/ro.out" 2>"$r7/ro.err"
r7_ro_rc=$?
r14_eq 0 "$r7_ro_rc" "R14-7 readonly-scrub child driver completes (stub die returns)"
grep -qF "R14-SCRUB-DIE: could not scrub inherited variable PGHOSTADDR before loading $r7/ro/live/spawn.env" "$r7/ro.err" \
  && r14_ok "R14-7 readonly PGHOSTADDR triggers the exact fail-closed die message" \
  || r14_bad "R14-7 ro err: $(cat "$r7/ro.err")"
grep -q '^STATE PGHOSTADDR=r14-ro-addr$' "$r7/ro.out" \
  && r14_ok "R14-7 readonly PGHOSTADDR survives the failed unset" \
  || r14_bad "R14-7 PGHOSTADDR did not survive: $(cat "$r7/ro.out")"
for k in PGSERVICE PGPORT PGUSER SPAWN_DATABASE_URL DATABASE_URL CREDENTIALS_DIRECTORY SPAWN_INTEGRATE_DRAIN_SECS; do
  if grep -q "^STATE $k=<unset>$" "$r7/ro.out"; then r14_ok "R14-7 ro mode scrubbed $k"; else r14_bad "R14-7 ro $k not unset: $(grep "^STATE $k=" "$r7/ro.out")"; fi
done
grep -q '^STATE spawn_env_failed=1$' "$r7/ro.out" \
  && r14_ok "R14-7 spawn_env_failed latched to 1" \
  || r14_bad "R14-7 latch wrong: $(tail -1 "$r7/ro.out")"
timeout 5 bash "$W/r14-scrub-child.sh" "$scrubfn" ok "$r7/ok" >"$r7/ok.out" 2>"$r7/ok.err"
r7_ok_rc=$?
r14_eq 0 "$r7_ok_rc" "R14-7 positive-scrub child completes"
if [ ! -s "$r7/ok.err" ]; then r14_ok "R14-7 positive scrub emits no die"; else r14_bad "R14-7 ok err: $(cat "$r7/ok.err")"; fi
for k in PGHOSTADDR PGSERVICE PGPORT PGUSER PGPASSWORD PGOPTIONS PGPASSFILE \
         SPAWN_DATABASE_URL DATABASE_URL CREDENTIALS_DIRECTORY SPAWN_INTEGRATE_DRAIN_SECS; do
  if grep -q "^STATE $k=<unset>$" "$r7/ok.out"; then r14_ok "R14-7 ok mode scrubbed $k (every PG* prefix name)"; else r14_bad "R14-7 ok $k survived: $(grep "^STATE $k=" "$r7/ok.out")"; fi
done
grep -q '^STATE spawn_env_failed=0$' "$r7/ok.out" \
  && r14_ok "R14-7 positive scrub leaves spawn_env_failed=0" \
  || r14_bad "R14-7 ok latch wrong"

# === R14-8: --db-exec parser/argv/env matrix via recorder ==================
r8="$W/r14-8"
mkdir -p "$r8"
r14_db_case() { # <label> <url> <clean> <pass> [forbidden...]
  local label=$1 url=$2 clean=$3 pass=$4
  shift 4
  rm -f "$W/rec.argv" "$W/rec.env"
  export SPAWN_DATABASE_URL="$url"
  export PGPASSWORD=inherited-pw PGHOST=inherited-host
  local rc=0
  deploy_with_db "$W/r14rec" psql -XAtq -c 'select 1' >"$r8/case.out" 2>"$r8/case.err" || rc=$?
  if [ "$rc" -ne 0 ]; then r14_bad "R14-8 $label deploy_with_db rc=$rc stderr=$(cat "$r8/case.err")"; return; fi
  if [ ! -e "$W/rec.argv" ]; then r14_bad "R14-8 $label recorder never ran"; return; fi
  r14_py_run "R14-8 $label" "$W/r14-dbparse.py" "$W/rec.argv" "$W/rec.env" "$clean" "$pass" "10" "$@"
}
r14_db_fail() { # <label> <url>
  local label=$1 url=$2
  rm -f "$W/rec.argv" "$W/rec.env"
  export SPAWN_DATABASE_URL="$url"
  local rc=0
  deploy_with_db "$W/r14rec" psql >/dev/null 2>&1 || rc=$?
  if [ "$rc" -eq 1 ] && [ ! -e "$W/rec.argv" ]; then
    r14_ok "R14-8 fail $label: rc1, recorder never exec'd"
  else
    r14_bad "R14-8 fail $label: rc=$rc rec=$([ -e "$W/rec.argv" ] && echo ran || echo absent)"
  fi
}
r14_db_case C1-encoded-password-key \
  'postgres://127.0.0.1:56458/r14db?%70assword=enc-key-secret' \
  'postgres://127.0.0.1:56458/r14db' 'enc-key-secret' 'enc-key-secret'
r14_db_case C2-double-password-last-wins \
  'postgres://127.0.0.1:56458/r14db?password=first-pw&sslmode=require&password=last-pw' \
  'postgres://127.0.0.1:56458/r14db?sslmode=require' 'last-pw' 'first-pw' 'last-pw'
r14_db_case C3-hash-survives-verbatim \
  'postgres://127.0.0.1:56458/r14db?password=a#b' \
  'postgres://127.0.0.1:56458/r14db' 'a#b' 'a#b'
r14_db_case C4-plus-is-literal \
  'postgres://127.0.0.1:56458/r14db?password=a+b' \
  'postgres://127.0.0.1:56458/r14db' 'a+b' 'a+b'
r14_db_case C5-conninfo-escaped-quote \
  "host=127.0.0.1 port=56458 dbname=r14db password='s\\'ec ret' sslmode=require" \
  "host='127.0.0.1' port='56458' dbname='r14db' sslmode='require'" \
  "s'ec ret" "s'ec ret"
r14_db_case C6-userinfo-percent-decode \
  'postgres://r14user:p%40ssw0rd@127.0.0.1:56458/r14db' \
  'postgres://r14user@127.0.0.1:56458/r14db' 'p@ssw0rd' 'p@ssw0rd'
r14_db_case C7-no-password-pops-inherited \
  'postgres://127.0.0.1:56458/r14db?sslmode=disable' \
  'postgres://127.0.0.1:56458/r14db?sslmode=disable' '<unset>'
r14_db_fail F1-empty ''
r14_db_fail F2-whitespace '   '
r14_db_fail F3-case-variant-query-key 'postgres://127.0.0.1:56458/r14db?Password=secret'
r14_db_fail F4-case-variant-conninfo 'host=127.0.0.1 PASSWORD=secret'
r8_bd=0
checked_env_python --db-exec >/dev/null 2>&1 || r8_bd=$?
r14_eq 2 "$r8_bd" "R14-8 --db-exec without -- dispatch rc2"
r8_bd=0
checked_env_python --db-exec bogus >/dev/null 2>&1 || r8_bd=$?
r14_eq 2 "$r8_bd" "R14-8 --db-exec bogus dispatch rc2"
r8_bd=0
deploy_with_db >/dev/null 2>&1 || r8_bd=$?
r14_eq 2 "$r8_bd" "R14-8 deploy_with_db with no command rc2"
unset PGPASSWORD PGHOST SPAWN_DATABASE_URL

# === R14-9: nested CR strip + producer-wait/read-ok/tamper streams =======
r9="$W/r14-9"
mkdir -p "$r9/cred-bare" "$r9/cred-crlf"
printf 'cred-bare-cr\r' > "$r9/cred-bare/spawn.database-url"
chmod 600 "$r9/cred-bare/spawn.database-url"
printf 'cred-crlf-value\r\n' > "$r9/cred-crlf/spawn.database-url"
chmod 600 "$r9/cred-crlf/spawn.database-url"
cat > "$r9/bare.env" <<R14R9B
CREDENTIALS_DIRECTORY=$r9/cred-bare
SPAWN_OTHER=ok9
R14R9B
cat > "$r9/crlf.env" <<R14R9C
CREDENTIALS_DIRECTORY=$r9/cred-crlf
SPAWN_DATABASE_URL=postgres://decoy/db
SPAWN_OTHER=ok9
R14R9C
chmod 600 "$r9/bare.env" "$r9/crlf.env"
r9_rc=0
checked_env_python --dump "$r9/bare.env" >/dev/null 2>&1 || r9_rc=$?
r14_eq 1 "$r9_rc" "R14-9 bare trailing CR credential -> --dump rc1 (control-byte rejection)"
r9_sent="$r9/exec-ran"
rm -f "$r9_sent"
r9_rc=0
checked_env_python --exec "$r9/bare.env" -- sh -c 'touch "$1"' _ "$r9_sent" >/dev/null 2>&1 || r9_rc=$?
r14_eq 1 "$r9_rc" "R14-9 bare-CR credential -> --exec rc1"
if [ ! -e "$r9_sent" ]; then r14_ok "R14-9 bare-CR exec child absent"; else r14_bad "R14-9 bare-CR exec ran"; fi
unset SPAWN_OTHER
r9_lrc=0
load_checked_env_file "$r9/bare.env" >/dev/null 2>&1 || r9_lrc=$?
r14_eq 1 "$r9_lrc" "R14-9 bare-CR credential -> real loader rc1"
r14_eq '' "${SPAWN_OTHER-}" "R14-9 failed loader exports nothing (zero partial)"
r9_rc=0
checked_env_python --dump "$r9/crlf.env" > "$r9/crlf.bin" 2>/dev/null || r9_rc=$?
r14_eq 0 "$r9_rc" "R14-9 CRLF credential -> --dump rc0 (nested LF+CR strip)"
if python3 -I - "$r9/crlf.bin" <<'R14PY'
import sys
t = open(sys.argv[1], "rb").read().split(b"\0")
p = {}
i = 1
n = int(t[0])
for _ in range(n):
    p[t[i].decode()] = t[i + 1].decode()
    i += 2
assert p["SPAWN_DATABASE_URL"] == "cred-crlf-value", repr(p["SPAWN_DATABASE_URL"])
assert "\r" not in p["SPAWN_DATABASE_URL"] and "\n" not in p["SPAWN_DATABASE_URL"]
print("CRLF nested strip exact")
R14PY
then r14_ok "R14-9 CRLF secret stripped to exactly cred-crlf-value"
else r14_bad "R14-9 CRLF parse failed"; fi
unset SPAWN_DATABASE_URL SPAWN_OTHER
r9_lrc=0
load_checked_env_file "$r9/crlf.env" >/dev/null 2>&1 || r9_lrc=$?
r14_eq 0 "$r9_lrc" "R14-9 CRLF credential -> real loader rc0"
r14_eq 'cred-crlf-value' "${SPAWN_DATABASE_URL-}" "R14-9 loader exports the stripped CRLF secret"
unset SPAWN_DATABASE_URL SPAWN_OTHER
for m in dump-complete7 dump-truncated dump-tamper-lce; do
  timeout 5 bash "$W/r14-stub-child.sh" "$pyfn" "$loadfn" "$checkfn" "$r9" "$m" \
    >"$r9/$m.out" 2>"$r9/$m.err" || true
done
if grep -q '^LOAD_RC=1$' "$r9/dump-complete7.out" && grep -q '^KEY=\[<unset>\]$' "$r9/dump-complete7.out"; then
  r14_ok "R14-9 complete NUL stream but producer rc7 -> loader rc1, zero export (P2-2 wait)"
else r14_bad "R14-9 complete7: $(cat "$r9/dump-complete7.out" "$r9/dump-complete7.err")"; fi
if grep -q '^LOAD_RC=1$' "$r9/dump-truncated.out" && grep -q '^KEY_A=\[<unset>\]$' "$r9/dump-truncated.out"; then
  r14_ok "R14-9 truncated NUL stream -> loader rc1, zero export (read-ok latch)"
else r14_bad "R14-9 truncated: $(cat "$r9/dump-truncated.out" "$r9/dump-truncated.err")"; fi
if grep -q '^LOAD_RC=1$' "$r9/dump-tamper-lce.out" && grep -q '^LCE_I=\[<unset>\]$' "$r9/dump-tamper-lce.out"; then
  r14_ok "R14-9 tampered _lce_i stream -> bash _lce_* arm returns 1, loop index never hijacked"
else r14_bad "R14-9 tamper: $(cat "$r9/dump-tamper-lce.out" "$r9/dump-tamper-lce.err")"; fi

if [ "$r14_fail" -ne 0 ]; then
  echo "r14-selftest: FAILURES above ($r14_fail), assertions run=$r14_n"
  exit 1
fi
echo "r14-selftest: all $r14_n R14 teeth passed (R14-1 allowlist/loader; R14-2 check messages; R14-3 reader protocol; R14-4 required-die; R14-5 credential swap; R14-6 URL fail-closed; R14-7 scrub; R14-8 db-exec matrix; R14-9 CR/stub streams)"
R14SELF
check "R14 behavioral: R14-1..R14-9 Mac24 Codex CR R13 closure teeth (153 assertions against extracted real bodies: P1-1 positive allowlist loader/dump/exec + declare-i zero-partial; P1-2 check messages; P1-3 three-token reader + required-die callers; P1-4/P1-5 credential swap + blank URL fail-closed; P1-6 scrub loop; P1-7 db-exec 7-case matrix + fail-closed + rc2; P2-1 nested CR; P2-2 producer wait/read-ok)" \
  bash "$r5_tmpd/r14-selftest.sh" "$r5_tmpd/r14-work" "$r5_tmpd/r12-check-env-python.fn" "$r5_tmpd/r11-load-env.fn" "$r5_tmpd/r10-check-env.fn" "$r5_tmpd/r8-read.fn" "$r5_tmpd/r14-dbexec.fn" "$r5_tmpd/r14-scrub.fn" "$r5_tmpd/r8-trim.fn" "$r5_tmpd/r8-validate.fn"
check "R14-P1-3 pin: exactly two live/spawn.env drain callers append the required die suffix, plus the env_file and SPAWN_SOURCE_HOLD_SECS sites" \
  bash -c 'n=$(grep -cF "die \"could not read SPAWN_INTEGRATE_DRAIN_SECS from \$live/spawn.env\"" "$1"); [ "$n" -eq 2 ] && grep -qF "die \"could not read SPAWN_INTEGRATE_DRAIN_SECS from \$env_file\"" "$1" && grep -qF "die \"could not read SPAWN_SOURCE_HOLD_SECS from \$live/spawn.env\"" "$1"' _ "$r10_deploy"
check "R14-P1-3 pin: the three phase2 edge-auth optional readers capture _rea_rc and map rc3 to an empty token" \
  bash -c 'n=$(grep -cF "local _rea_rc=\$?" "$1"); m=$(grep -cF "if [ \"\$_rea_rc\" -eq 3 ]; then" "$1"); [ "$n" -eq 3 ] && [ "$m" -eq 3 ]' _ "$r10_deploy"
check "R14-P1-3 pin: sync_node_edge_env maps reader rc3 to absent and fails closed on rc1" \
  bash -c 'grep -qF "read_env_var_from_file \"\$spawn_env\" SPAWN_SERVE_TOKEN spawn_tok || {" "$1" && grep -qF "if [ \"\$rc\" -eq 3 ]; then" "$1" && grep -qF "phase2 edge auth refused: could not read SPAWN_SERVE_TOKEN from \$spawn_env (reader exit \$rc)" "$1"' _ "$r10_deploy"
check "R14-P1-3 pin: read_unit_env_setting maps reader rc3 to continue (unit key absent) and reports rc1" \
  bash -c 'grep -qF "local rues_rc=\$?" "$1" && grep -qF "if [ \"\$rues_rc\" -eq 3 ]; then continue; fi" "$1"' _ "$r10_deploy"
check "R14-P1-7 pin: engine main dispatches --db-exec only with the -- marker and a command (bad dispatch returns 2)" \
  bash -c 'grep -qF "if len(argv) < 3 or argv[1] != \"--\":" "$1" && grep -qF "return mode_db_exec(argv[2:])" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R14-P2-1 pin: the trailing-CR strip is nested inside the LF-strip branch (8-space indent)" \
  grep -qF '        if secret.endswith("\r"):' "$r5_tmpd/r12-check-env-python.fn"
check "R14-P2-1 pin: bare CR/LF/NUL credential bytes are rejected as err after the nested strip" \
  grep -qF 'if secret == "" or "\n" in secret or "\r" in secret or "\x00" in secret:' "$r5_tmpd/r12-check-env-python.fn"


# === R15: Mac24 Codex High CR R14 closure (P1-1..P1-3, P2-1..P2-2) =======
# The validated suite body is embedded verbatim in the quoted R15SELF
# heredoc below and runs against the SAME extracted real function bodies as
# the pins (plus whole-deploy.sh sourcing children for the restart chain).
cat > "$r5_tmpd/r15-selftest.sh" <<'R15SELF'
#!/bin/bash
# R15 teeth — permanent closure of Mac24 Codex High CR R14 on head a3b3aab.
# Covers the five R15 contract groups against the EXTRACTED REAL function
# bodies (same extraction the static pins use) and, for the unit/restart
# orchestration, children that source the whole real deploy/deploy.sh:
#   R15-1 P1-1 read_unit_env_setting classifies missing (rc3 -> default
#         continue), chmod-000/FIFO (rc1 -> exact diagnostic + return 1)
#         and a readable value (adopted); the raw reader maps good/absent/
#         missing/chmod000 directly.
#   R15-2 P1-1 restart_legacy_rollback_units (three read sites) and
#         restart_go_uds (two read sites) propagate `|| return` under
#         `set +e -u`; an EXIT-trap-like cleanup still runs release_hold +
#         record_finished with the propagated status and no nounset abort;
#         all-good scenarios return 0 and the trap records status=0.
#   R15-3 P1-2 whitespace-only credential secrets ("   \n", "\t \n") fail
#         --dump rc1 with an empty stream, --exec rc1 with the child absent,
#         and the real loader rc1 with spawn_env_failed=1 /
#         spawn_env_loaded=0 and zero exports.
#   R15-4 P1-3 byte-exact DB password path: %ff%80+a%26b in userinfo and in
#         ?password= reaches the child recorder os.environb as
#         ff 80 2b 61 26 62 under the ambient UTF-8 locale AND under
#         LC_ALL=C PYTHONCOERCECLOCALE=0; no U+FFFD (ef bf bd); the raw
#         secret bytes and the percent text never appear in argv; %c3%a9
#         stays c3 a9; a raw-byte conninfo password round-trips via
#         os.fsencode; %50assword / %00 / blank fail closed.
#   R15-5 P2-1 the two guarded dynamic-FD opens fail cleanly under
#         `set -euo pipefail` + `ulimit -n 10`: the reader returns 1 with
#         out/found reset and a caller latch, the loader returns 1 with
#         spawn_env_failed=1 and no export, and the shell stderr stays alive.
set -u
set +e
work=${1:?usage: r15-selftest.sh <work> <repo> <py.fn> <read.fn> <load.fn> <dbexec.fn>}
repo=${2:?}
pyfn=${3:?}
readfn=${4:?}
loadfn=${5:?}
dbexecfn=${6:?}
W=$work
mkdir -p "$W"
r15_fail=0
r15_n=0
r15_ok() { r15_n=$((r15_n + 1)); printf 'r15-selftest ok %03d: %s\n' "$r15_n" "$1"; }
r15_bad() { r15_fail=$((r15_fail + 1)); printf 'r15-selftest FAIL: %s\n' "$1"; }
r15_eq() {
  if [ "$1" = "$2" ]; then r15_ok "$3"; else r15_bad "$3 (expected [$1] got [$2])"; fi
}
r15_py_assert() {
  local label=$1 py=$2
  shift 2
  local out rc=0
  out=$(python3 -I "$py" "$@" 2>&1) || rc=$?
  if [ "$rc" -eq 0 ]; then r15_ok "$label"; else r15_bad "$label: $out"; fi
}
echo "r15-selftest: start uid=$(id -u) ambient LC_ALL=${LC_ALL-<unset>} LANG=${LANG-<unset>} bash=$BASH_VERSION"
# shellcheck disable=SC1090
. "$pyfn"
# shellcheck disable=SC1090
. "$readfn"
# shellcheck disable=SC1090
. "$loadfn"
# shellcheck disable=SC1090
. "$dbexecfn"
unset PGPASSWORD PGHOST PGHOSTADDR PGPORT PGUSER PGDATABASE PGPASSFILE PGOPTIONS PGSERVICE \
  SPAWN_DATABASE_URL DATABASE_URL CREDENTIALS_DIRECTORY SPAWN_R15_KEY SPAWN_R15_KEEP \
  LC_ALL PYTHONCOERCECLOCALE 2>/dev/null || true

# === R15-1: reader classification + read_unit_env_setting rc3/rc1 ===========
R1=$W/r15-1
mkdir -p "$R1/units" "$R1/home"
printf 'SPAWN_R15_KEY=127.0.0.1:9999\n' > "$R1/good.env"
chmod 600 "$R1/good.env"
: > "$R1/empty.env"
chmod 600 "$R1/empty.env"
printf 'SPAWN_R15_KEY=secret-should-not-be-adopted\n' > "$R1/unread.env"
chmod 000 "$R1/unread.env"
mkfifo "$R1/fifo.env"
r15_o=""; r15_f=""; r15_rc=0
read_env_var_from_file "$R1/good.env" SPAWN_R15_KEY r15_o r15_f || r15_rc=$?
r15_eq 0 "$r15_rc" "R15-1 reader good file rc0"
r15_eq '127.0.0.1:9999' "$r15_o" "R15-1 reader adopts the exact value"
r15_eq 1 "$r15_f" "R15-1 reader found flag=1"
r15_o=""; r15_f=""; r15_rc=0
read_env_var_from_file "$R1/empty.env" SPAWN_R15_KEY r15_o r15_f || r15_rc=$?
r15_eq 0 "$r15_rc" "R15-1 key-absent file rc0 (absent token)"
r15_eq '' "$r15_o" "R15-1 absent value is empty"
r15_eq 0 "$r15_f" "R15-1 absent found flag=0"
r15_o=""; r15_f=""; r15_rc=0
read_env_var_from_file "$R1/no-such.env" SPAWN_R15_KEY r15_o r15_f || r15_rc=$?
r15_eq 3 "$r15_rc" "R15-1 missing path rc3 (ENOENT classification)"
r15_eq 0 "$r15_f" "R15-1 missing found flag=0"
if [ "$(id -u)" -ne 0 ]; then
  r15_o=""; r15_f=""; r15_rc=0
  read_env_var_from_file "$R1/unread.env" SPAWN_R15_KEY r15_o r15_f 2>/dev/null || r15_rc=$?
  r15_eq 1 "$r15_rc" "R15-1 chmod-000 file reader rc1 (EACCES guard class)"
  r15_eq '' "$r15_o" "R15-1 chmod-000 value never adopted"
else
  r15_bad "R15-1 chmod-000 tooth requires a non-root uid (running as root)"
fi
printf '[Service]\nEnvironmentFile=%s/no-such.env\n' "$R1" > "$R1/units/u-missing.service"
printf '[Service]\nEnvironmentFile=%s/unread.env\n' "$R1" > "$R1/units/u-unread.service"
printf '[Service]\nEnvironmentFile=%s/fifo.env\n' "$R1" > "$R1/units/u-fifo.service"
printf '[Service]\nEnvironmentFile=%s/good.env\n' "$R1" > "$R1/units/u-good.service"
printf '[Service]\nEnvironmentFile=%s/empty.env\n' "$R1" > "$R1/units/u-empty.service"
cat > "$W/r15-rues-child.sh" <<'R15RUESSH'
#!/bin/bash
set -u
REPO=$1; A=$2
cd "$REPO" || exit 98
export SPAWN_UNIT_DIR="$A/units" HOME="$A/home" XDG_CONFIG_HOME="$A/home/.config"
mkdir -p "$HOME"
# shellcheck disable=SC1090
. "$REPO/deploy/deploy.sh" >/dev/null 2>&1 || { echo "RUES SOURCE_FAIL"; exit 99; }
for u in u-missing u-unread u-fifo u-good u-empty; do
  addr=""
  rc=0
  read_unit_env_setting "$u.service" "" SPAWN_R15_KEY 127.0.0.1:18096 addr \
    >"$A/$u.out" 2>"$A/$u.err" || rc=$?
  printf 'RUES %s RC=%s ADDR=%s\n' "$u" "$rc" "$addr"
done
R15RUESSH
chmod +x "$W/r15-rues-child.sh"
timeout 30 bash "$W/r15-rues-child.sh" "$repo" "$R1" > "$R1/child.out" 2> "$R1/child.stderr"
r15_eq 0 "$?" "R15-1 rues child completed inside the 30s timeout"
while IFS= read -r line; do
  case "$line" in
  'RUES u-missing RC=0 ADDR=127.0.0.1:18096')
    r15_ok "R15-1 missing EnvironmentFile -> reader rc3 continue keeps the default" ;;
  'RUES u-good RC=0 ADDR=127.0.0.1:9999')
    r15_ok "R15-1 readable EnvironmentFile value is adopted" ;;
  'RUES u-empty RC=0 ADDR=127.0.0.1:18096')
    r15_ok "R15-1 empty EnvironmentFile (key absent) keeps the default" ;;
  'RUES u-unread RC=1 ADDR=')
    r15_ok "R15-1 chmod-000 EnvironmentFile -> read_unit_env_setting rc1 with empty out" ;;
  'RUES u-fifo RC=1 ADDR=')
    r15_ok "R15-1 FIFO EnvironmentFile -> rc1 (S_ISREG guard), no hang" ;;
  *) r15_bad "R15-1 unexpected rues child line: [$line]" ;;
  esac
done < "$R1/child.out"
if grep -qF "deploy: precheck failed: cannot read SPAWN_R15_KEY from $R1/unread.env (reader exit 1)" "$R1/u-unread.err"; then
  r15_ok "R15-1 chmod-000 caller emits the exact fail-closed stderr diagnostic"
else
  r15_bad "R15-1 chmod-000 diagnostic missing: $(cat "$R1/u-unread.err" 2>/dev/null)"
fi
if grep -qF "deploy: precheck failed: cannot read SPAWN_R15_KEY from $R1/fifo.env (reader exit 1)" "$R1/u-fifo.err"; then
  r15_ok "R15-1 FIFO caller emits the exact fail-closed stderr diagnostic"
else
  r15_bad "R15-1 FIFO diagnostic missing: $(cat "$R1/u-fifo.err" 2>/dev/null)"
fi
if grep -lq 'unbound variable' "$R1"/u-*.err "$R1/child.stderr" 2>/dev/null; then
  r15_bad "R15-1 nounset abort in the rues child"
else
  r15_ok "R15-1 rues path has no nounset abort"
fi
chmod 600 "$R1/unread.env" 2>/dev/null || true

# === R15-2: restart step propagation + on_exit-like trap continuation ======
R2=$W/r15-2
mkdir -p "$R2"
printf 'SPAWN_SERVE_ADDRESS=127.0.0.1:8787\n' > "$R2/good-serve.env"; chmod 600 "$R2/good-serve.env"
printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:18096\n' > "$R2/good-gw.env"; chmod 600 "$R2/good-gw.env"
printf 'JEV_RELAY_ADDRESS=127.0.0.1:8790\n' > "$R2/good-jev.env"; chmod 600 "$R2/good-jev.env"
printf 'SPAWN_SERVE_ADDRESS=127.0.0.1:8787\n' > "$R2/good-edge.env"; chmod 600 "$R2/good-edge.env"
printf 'SPAWN_SERVE_ADDRESS=127.0.0.1:9901\n' > "$R2/unread-serve.env"; chmod 000 "$R2/unread-serve.env"
printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:9902\n' > "$R2/unread-gw.env"; chmod 000 "$R2/unread-gw.env"
printf 'JEV_RELAY_ADDRESS=127.0.0.1:9903\n' > "$R2/unread-jev.env"; chmod 000 "$R2/unread-jev.env"
printf 'SPAWN_SERVE_ADDRESS=127.0.0.1:9904\n' > "$R2/unread-edge.env"; chmod 000 "$R2/unread-edge.env"
printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:9905\n' > "$R2/unread-gw2.env"; chmod 000 "$R2/unread-gw2.env"
r15_mkunit() { # <units-dir> <unit-name> <env-file>
  mkdir -p "$R2/$1"
  printf '[Service]\nEnvironmentFile=%s\n' "$3" > "$R2/$1/$2"
}
# leg1: the FIRST legacy read (spawn-serve) fails.
r15_mkunit units-leg1 spawn-serve.service "$R2/unread-serve.env"
r15_mkunit units-leg1 spawn-node-gateway.service "$R2/good-gw.env"
r15_mkunit units-leg1 spawn-jev-relay.service "$R2/good-jev.env"
r15_mkunit units-leg1 spawn-node-edge.service "$R2/good-edge.env"
r15_mkunit units-leg1 spawn-node-gw.service "$R2/good-gw.env"
# leg2: serve good; the gateway read fails.
r15_mkunit units-leg2 spawn-serve.service "$R2/good-serve.env"
r15_mkunit units-leg2 spawn-node-gateway.service "$R2/unread-gw.env"
r15_mkunit units-leg2 spawn-jev-relay.service "$R2/good-jev.env"
r15_mkunit units-leg2 spawn-node-edge.service "$R2/good-edge.env"
r15_mkunit units-leg2 spawn-node-gw.service "$R2/good-gw.env"
# leg3: serve+gateway good; the jev read fails.
r15_mkunit units-leg3 spawn-serve.service "$R2/good-serve.env"
r15_mkunit units-leg3 spawn-node-gateway.service "$R2/good-gw.env"
r15_mkunit units-leg3 spawn-jev-relay.service "$R2/unread-jev.env"
r15_mkunit units-leg3 spawn-node-edge.service "$R2/good-edge.env"
r15_mkunit units-leg3 spawn-node-gw.service "$R2/good-gw.env"
# legok: every legacy read succeeds.
r15_mkunit units-legok spawn-serve.service "$R2/good-serve.env"
r15_mkunit units-legok spawn-node-gateway.service "$R2/good-gw.env"
r15_mkunit units-legok spawn-jev-relay.service "$R2/good-jev.env"
r15_mkunit units-legok spawn-node-edge.service "$R2/good-edge.env"
r15_mkunit units-legok spawn-node-gw.service "$R2/good-gw.env"
# go1: the FIRST go-uds read (spawn-node-edge) fails.
r15_mkunit units-go1 spawn-serve.service "$R2/good-serve.env"
r15_mkunit units-go1 spawn-node-gateway.service "$R2/good-gw.env"
r15_mkunit units-go1 spawn-jev-relay.service "$R2/good-jev.env"
r15_mkunit units-go1 spawn-node-edge.service "$R2/unread-edge.env"
r15_mkunit units-go1 spawn-node-gw.service "$R2/good-gw.env"
# go2: edge read good; the gw read fails.
r15_mkunit units-go2 spawn-serve.service "$R2/good-serve.env"
r15_mkunit units-go2 spawn-node-gateway.service "$R2/good-gw.env"
r15_mkunit units-go2 spawn-jev-relay.service "$R2/good-jev.env"
r15_mkunit units-go2 spawn-node-edge.service "$R2/good-edge.env"
r15_mkunit units-go2 spawn-node-gw.service "$R2/unread-gw2.env"
# gook: every go-uds read succeeds.
r15_mkunit units-gook spawn-serve.service "$R2/good-serve.env"
r15_mkunit units-gook spawn-node-gateway.service "$R2/good-gw.env"
r15_mkunit units-gook spawn-jev-relay.service "$R2/good-jev.env"
r15_mkunit units-gook spawn-node-edge.service "$R2/good-edge.env"
r15_mkunit units-gook spawn-node-gw.service "$R2/good-gw.env"
cat > "$W/r15-restart-child.sh" <<'R15RCHILD'
#!/bin/bash
# One R15-2 restart propagation scenario. Exits with the step rc so the EXIT
# trap (mimicking deploy's on_exit cleanup ordering) observes the status.
set -u
REPO=$1; R2=$2; SCEN=$3
cd "$REPO" || exit 98
export SPAWN_UNIT_DIR="$R2/units-$SCEN"
export HOME="$R2/home" XDG_CONFIG_HOME="$R2/home/.config"
export SPAWN_LIVE="$R2/live"
export SPAWN_NODE_EDGE_ENV="$R2/node-edge.env"
mkdir -p "$SPAWN_UNIT_DIR" "$HOME" "$SPAWN_LIVE"
TRACE="$R2/trace-$SCEN"
: > "$TRACE"
# shellcheck disable=SC1090
. "$REPO/deploy/deploy.sh" >/dev/null 2>&1 || { echo "RCHILD SOURCE_FAIL"; exit 99; }
# The mandated probe mode: errexit off, nounset still on.
set +e -u
core_sock_timeout_secs=1
stopped=0
systemctl() { printf 'systemctl %s\n' "$*" >> "$TRACE"; return 0; }
wait_for_unit_http_ready() { printf 'wait-http %s\n' "$*" >> "$TRACE"; return 0; }
wait_for_unit_uds_ready() { printf 'wait-uds %s\n' "$*" >> "$TRACE"; return 0; }
stop_together() { printf 'stop-together %s\n' "$*" >> "$TRACE"; return 0; }
restart_if_installed() { printf 'restart-if-installed %s\n' "$*" >> "$TRACE"; return 0; }
sync_node_edge_env() { printf 'sync-node-edge\n' >> "$TRACE"; return 0; }
write_phase2_rollback_marker() { printf 'write-marker\n' >> "$TRACE"; return 0; }
say() { :; }
die() { printf 'DIE %s\n' "$*" >&2; return 1; }
release_hold() { printf 'RELEASE_HOLD_RAN\n' >> "$TRACE"; }
record_finished() { printf 'RECORD_FINISHED_RAN status=%s\n' "$1" >> "$TRACE"; }
on_exit_like() {
  local st=$?
  set +e
  release_hold || true
  record_finished "$st" || true
}
trap on_exit_like EXIT
rc=0
case "$SCEN" in
  leg1 | leg2 | leg3 | legok) restart_legacy_rollback_units || rc=$? ;;
  go1 | go2 | gook) restart_go_uds || rc=$? ;;
  *) echo "RCHILD BAD_SCEN $SCEN"; exit 97 ;;
esac
printf 'STEP_RC=%s\n' "$rc"
exit "$rc"
R15RCHILD
chmod +x "$W/r15-restart-child.sh"
for scen in leg1 leg2 leg3 legok go1 go2 gook; do
  timeout 30 bash "$W/r15-restart-child.sh" "$repo" "$R2" "$scen" \
    > "$R2/$scen.out" 2> "$R2/$scen.err"
  r15_src=$?
  case "$scen" in
    legok | gook) want_src=0; want_step=0; want_trap=0 ;;
    *) want_src=1; want_step=1; want_trap=1 ;;
  esac
  r15_eq "$want_src" "$r15_src" "R15-2 $scen child exit code propagates the step rc (trap-preserved)"
  r15_eq "STEP_RC=$want_step" "$(grep '^STEP_RC=' "$R2/$scen.out" | head -1)" "R15-2 $scen reports STEP_RC=$want_step"
  if grep -q '^RELEASE_HOLD_RAN$' "$R2/trace-$scen"; then
    r15_ok "R15-2 $scen on_exit-like trap ran release_hold"
  else
    r15_bad "R15-2 $scen release_hold missing from trace: $(cat "$R2/trace-$scen" 2>/dev/null)"
  fi
  r15_eq "RECORD_FINISHED_RAN status=$want_trap" "$(grep '^RECORD_FINISHED_RAN' "$R2/trace-$scen" | head -1)" \
    "R15-2 $scen trap records deploy.finished with status=$want_trap"
  if grep -q 'unbound variable' "$R2/$scen.err"; then
    r15_bad "R15-2 $scen nounset abort under set +e -u: $(cat "$R2/$scen.err")"
  else
    r15_ok "R15-2 $scen no nounset abort under set +e -u"
  fi
done
r15_err_has() { # <scen> <substring> <label>
  if grep -qF "$2" "$R2/$1.err"; then r15_ok "$3"; else r15_bad "$3: stderr=$(cat "$R2/$1.err" 2>/dev/null)"; fi
}
r15_trace_has() {
  if grep -qF "$2" "$R2/trace-$1"; then r15_ok "$3"; else r15_bad "$3: trace=$(cat "$R2/trace-$1" 2>/dev/null)"; fi
}
r15_trace_absent() {
  if ! grep -qF "$2" "$R2/trace-$1"; then r15_ok "$3"; else r15_bad "$3: trace=$(cat "$R2/trace-$1" 2>/dev/null)"; fi
}
r15_err_has leg1 "deploy: precheck failed: cannot read SPAWN_SERVE_ADDRESS from $R2/unread-serve.env (reader exit 1)" \
  "R15-2 leg1 fails at the spawn-serve read with the exact diagnostic"
r15_trace_absent leg1 "systemctl" "R15-2 leg1 returns before any systemctl/restart side effect"
r15_err_has leg2 "deploy: precheck failed: cannot read SPAWN_NODE_GATEWAY_LISTEN from $R2/unread-gw.env (reader exit 1)" \
  "R15-2 leg2 fails at the spawn-node-gateway read"
r15_trace_has leg2 "systemctl --user restart spawn-node-gateway.service" "R15-2 leg2 restarted the gateway before its read"
r15_trace_absent leg2 "restart spawn-jev-relay.service" "R15-2 leg2 stops before the jev restart/read"
r15_err_has leg3 "deploy: precheck failed: cannot read JEV_RELAY_ADDRESS from $R2/unread-jev.env (reader exit 1)" \
  "R15-2 leg3 fails at the spawn-jev-relay read"
r15_trace_has leg3 "systemctl --user restart spawn-jev-relay.service" "R15-2 leg3 restarted jev before its read"
r15_trace_absent leg3 "restart-if-installed spawn-node-gateway.path" "R15-2 leg3 stops before the path-unit restarts"
r15_trace_has legok "restart-if-installed spawn-jev-relay.path" "R15-2 legok happy path reaches the final path restarts"
r15_err_has go1 "deploy: precheck failed: cannot read SPAWN_SERVE_ADDRESS from $R2/unread-edge.env (reader exit 1)" \
  "R15-2/R16-P1-1 go1 fails at the spawn-node-edge read (now the pre-stop pre-resolve)"
r15_trace_has go1 "sync-node-edge" "R15-2 go1 ran sync_node_edge_env first"
# R16 P1-1: the edge/gw addresses are resolved BEFORE spawn-core start, the
# marker and every legacy/Go stop/restart, so the bad edge file must leave
# the whole cutover side-effect-free. These three assertions were `has` under
# R15's late-read ordering and are flipped to `absent` in place (same count).
r15_trace_absent go1 "systemctl --user restart spawn-core.service" "R16-P1-1 go1 never starts spawn-core after the bad edge read"
r15_trace_absent go1 "stop-together spawn-serve.socket spawn-serve.service" "R16-P1-1 go1 never stops the legacy serve pair after the bad edge read"
r15_trace_absent go1 "systemctl --user restart spawn-node-edge.service spawn-node-gw.service spawn-node-out.service" \
  "R16-P1-1 go1 never restarts the three Go fronts after the bad edge read"
r15_err_has go2 "deploy: precheck failed: cannot read SPAWN_NODE_GATEWAY_LISTEN from $R2/unread-gw2.env (reader exit 1)" \
  "R15-2/R16-P1-1 go2 fails at the spawn-node-gw read (now the second pre-resolve)"
r15_trace_absent go2 "systemctl --user restart spawn-node-edge.service spawn-node-gw.service spawn-node-out.service" \
  "R16-P1-1 go2 never reaches the Go-front restart block after the bad gw read"
r15_trace_has gook "wait-http spawn-node-edge.service 127.0.0.1:8787 / 1" "R15-2 gook happy path probes the edge at the unit-derived address"
r15_trace_has gook "wait-http spawn-node-gw.service 127.0.0.1:18096 / 1" "R15-2 gook happy path probes the gw at the unit-derived address"
for f in "$R2"/unread-*.env; do chmod 600 "$f" 2>/dev/null || true; done

# === R15-3: whitespace-only credentials fail both modes + loader =======
R3=$W/r15-3
mkdir -p "$R3/cred-spaces" "$R3/cred-tabs"
printf '   \n' > "$R3/cred-spaces/spawn.database-url"
chmod 600 "$R3/cred-spaces/spawn.database-url"
printf '\t \n' > "$R3/cred-tabs/spawn.database-url"
chmod 600 "$R3/cred-tabs/spawn.database-url"
cat > "$R3/ws-spaces.env" <<EOF
CREDENTIALS_DIRECTORY=$R3/cred-spaces
SPAWN_DATABASE_URL=postgres://decoy:decoypw@127.0.0.1:5432/decoy
SPAWN_R15_KEEP=keepme
EOF
cat > "$R3/ws-tabs.env" <<EOF
CREDENTIALS_DIRECTORY=$R3/cred-tabs
SPAWN_DATABASE_URL=postgres://decoy:decoypw@127.0.0.1:5432/decoy
SPAWN_R15_KEEP=keepme
EOF
chmod 600 "$R3/ws-spaces.env" "$R3/ws-tabs.env"
for tag in spaces tabs; do
  envf="$R3/ws-$tag.env"
  dump_rc=0
  checked_env_python --dump "$envf" > "$R3/$tag.dump.out" 2> "$R3/$tag.dump.err" || dump_rc=$?
  r15_eq 1 "$dump_rc" "R15-3 $tag whitespace credential -> --dump rc1 (db_source.strip gate)"
  r15_eq 0 "$(wc -c < "$R3/$tag.dump.out")" "R15-3 $tag failed dump writes zero bytes (no partial NUL stream)"
  sent="$R3/$tag.exec-sent"
  rm -f "$sent"
  exec_rc=0
  checked_env_python --exec "$envf" -- sh -c 'touch "$1"' _ "$sent" >/dev/null 2> "$R3/$tag.exec.err" || exec_rc=$?
  r15_eq 1 "$exec_rc" "R15-3 $tag whitespace credential -> --exec rc1"
  if [ ! -e "$sent" ]; then r15_ok "R15-3 $tag --exec child never runs (no sentinel)"; else r15_bad "R15-3 $tag --exec child ran"; fi
  unset SPAWN_R15_KEEP SPAWN_DATABASE_URL
  spawn_env_loaded=0
  spawn_env_failed=0
  lrc=0
  if load_checked_env_file "$envf" >/dev/null 2> "$R3/$tag.load.err"; then
    spawn_env_loaded=1
  else
    lrc=$?
    spawn_env_failed=1
  fi
  r15_eq 1 "$lrc" "R15-3 $tag real loader rc1"
  r15_eq 1 "$spawn_env_failed" "R15-3 $tag startup latch spawn_env_failed=1"
  r15_eq 0 "$spawn_env_loaded" "R15-3 $tag spawn_env_loaded stays 0"
  r15_eq '<unset>' "${SPAWN_R15_KEEP-<unset>}" "R15-3 $tag failed loader exports no SPAWN_R15_KEEP (zero partial)"
  r15_eq '<unset>' "${SPAWN_DATABASE_URL-<unset>}" "R15-3 $tag failed loader exports no SPAWN_DATABASE_URL"
  unset SPAWN_R15_KEEP SPAWN_DATABASE_URL spawn_env_loaded spawn_env_failed
done

# === R15-4: byte-exact password path through --db-exec recorder ============
R4=$W/r15-4
mkdir -p "$R4"
cat > "$R4/r15-byterec.py" <<'R15REC'
import os
import sys

out = sys.argv[1]
pw = os.environb.get(b"PGPASSWORD", b"")
tmo = os.environb.get(b"PGCONNECT_TIMEOUT", b"")
with open(out, "wb") as f:
    f.write(b"PWD\0" + pw + b"\0")
    f.write(b"TMO\0" + tmo + b"\0")
with open(out + ".argv", "wb") as f:
    f.write(b"\0".join(os.fsencode(a) for a in sys.argv))
R15REC
cat > "$R4/r15-bytecheck.py" <<'R15CHK'
import sys

envf, argvf, want_hex, want_clean = sys.argv[1:5]
forbidden = sys.argv[5:]
env = open(envf, "rb").read()
argv_raw = open(argvf, "rb").read()
parts = env.split(b"\0")
assert parts[0] == b"PWD", parts[:1]
assert parts[1] == bytes.fromhex(want_hex), "pw=%s want=%s" % (parts[1].hex(), want_hex)
assert parts[2] == b"TMO", parts
assert parts[3] == b"10", parts
assert b"\xef\xbf\xbd" not in env, "U+FFFD replacement bytes in PGPASSWORD env"
argv = argv_raw.split(b"\0")
assert len(argv) >= 5, argv
assert argv[-3] == b"-w" and argv[-2] == b"-d", argv[-4:]
assert argv[-1] == want_clean.encode("utf-8", "surrogateescape"), argv[-1]
want_bytes = bytes.fromhex(want_hex)
assert want_bytes not in argv_raw, "raw password bytes leaked into argv"
assert b"\xef\xbf\xbd" not in argv_raw, "U+FFFD replacement bytes in argv"
for s in forbidden:
    assert s.encode("ascii") not in argv_raw, "forbidden text in argv: " + s
print("byte teeth exact pw=%s clean=%s" % (want_hex, want_clean))
R15CHK
r15_byte_case() { # <label> <url> <want-pw-hex> <want-clean> [forbidden-text...]
  local label=$1 url=$2 wanthex=$3 clean=$4
  shift 4
  local loc tag bin rc
  for loc in ambient c; do
    tag="$label/$loc"
    bin="$R4/$label-$loc.bin"
    rm -f "$bin" "$bin.argv"
    export SPAWN_DATABASE_URL="$url"
    if [ "$loc" = c ]; then
      export LC_ALL=C PYTHONCOERCECLOCALE=0
    else
      unset LC_ALL PYTHONCOERCECLOCALE
    fi
    rc=0
    deploy_with_db /usr/bin/python3 "$R4/r15-byterec.py" "$bin" \
      > "$R4/$label-$loc.out" 2> "$R4/$label-$loc.err" || rc=$?
    unset LC_ALL PYTHONCOERCECLOCALE
    if [ "$rc" -ne 0 ]; then
      r15_bad "$tag deploy_with_db rc=$rc stderr=$(cat "$R4/$label-$loc.err" 2>/dev/null)"
      continue
    fi
    if [ ! -s "$bin" ] || [ ! -s "$bin.argv" ]; then
      r15_bad "$tag recorder outputs missing"
      continue
    fi
    r15_py_assert "$tag: child os.environb PGPASSWORD exact $wanthex, timeout 10, clean argv, no U+FFFD/secret leak" \
      "$R4/r15-bytecheck.py" "$bin" "$bin.argv" "$wanthex" "$clean" "$@"
  done
  unset SPAWN_DATABASE_URL
}
r15_byte_fail() { # <label> <url>
  local label=$1 url=$2
  local bin="$R4/fail-$label.bin"
  rm -f "$bin" "$bin.argv"
  export SPAWN_DATABASE_URL="$url"
  local rc=0
  deploy_with_db /usr/bin/python3 "$R4/r15-byterec.py" "$bin" \
    >/dev/null 2> "$R4/fail-$label.err" || rc=$?
  unset SPAWN_DATABASE_URL
  if [ "$rc" -eq 1 ] && [ ! -e "$bin" ]; then
    r15_ok "R15-4 fail $label: rc1 and the byte recorder never exec'd"
  else
    r15_bad "R15-4 fail $label: rc=$rc recorder=$([ -e "$bin" ] && echo ran || echo absent) err=$(cat "$R4/fail-$label.err" 2>/dev/null)"
  fi
}
r15_byte_case D1-userinfo-bytes \
  'postgres://r15u:%ff%80+a%26b@127.0.0.1:56460/r15db' \
  'ff802b612662' 'postgres://r15u@127.0.0.1:56460/r15db' '%ff%80+a%26b'
r15_byte_case D2-query-bytes \
  'postgres://r15u@127.0.0.1:56460/r15db?password=%ff%80+a%26b' \
  'ff802b612662' 'postgres://r15u@127.0.0.1:56460/r15db' '%ff%80+a%26b'
r15_byte_case D3-utf8-preserved \
  'postgres://r15u:pass%c3%a9@127.0.0.1:56460/r15db' \
  '70617373c3a9' 'postgres://r15u@127.0.0.1:56460/r15db' '%c3%a9'
r15_rawpw=$'\xff\x80+a&b'
r15_byte_case D5-conninfo-raw-bytes \
  "host=127.0.0.1 port=56460 dbname=r15db password=$r15_rawpw" \
  'ff802b612662' "host='127.0.0.1' port='56460' dbname='r15db'"
r15_byte_fail F1-encoded-uppercase-P-key \
  'postgres://r15u@127.0.0.1:56460/r15db?%50assword=x'
r15_byte_fail F2-nul-query \
  'postgres://r15u@127.0.0.1:56460/r15db?password=%00'
r15_byte_fail F3-nul-userinfo \
  'postgres://r15u:%00@127.0.0.1:56460/r15db'
r15_byte_fail F4-whitespace-url '   '

# === R15-5: P2-1 guarded exec under tight ulimit + errexit ================
R5=$W/r15-5
mkdir -p "$R5"
printf 'SPAWN_R15_KEY=127.0.0.1:9999\n' > "$R5/good.env"
chmod 600 "$R5/good.env"
cat > "$W/r15-p21-child.sh" <<'R15P21CHILD'
#!/bin/bash
# R15 P2-1: the guarded dynamic-FD opens must classify FD-allocation failure
# as rc1 under set -euo pipefail + ulimit -n 10 instead of killing the shell;
# the caller latches; stderr must remain usable afterwards.
set -euo pipefail
MODE=$1; PYFN=$2; READFN=$3; LOADFN=$4; GOOD=$5
ulimit -n 10
# shellcheck disable=SC1090
. "$PYFN"
if [ "$MODE" = reader ]; then
  # shellcheck disable=SC1090
  . "$READFN"
  out=""; found=""; latch=0
  read_env_var_from_file "$GOOD" SPAWN_R15_KEY out found || latch=$?
  printf 'P21_READER_RC=%s OUT=[%s] FOUND=[%s] READER_LATCH=%s\n' "$latch" "$out" "$found" "$latch"
else
  # shellcheck disable=SC1090
  . "$LOADFN"
  spawn_env_failed=0
  rc=0
  if load_checked_env_file "$GOOD"; then
    rc=0
  else
    rc=$?
    spawn_env_failed=1
  fi
  printf 'P21_LOADER_RC=%s SPAWN_ENV_FAILED=%s KEY=[%s]\n' \
    "$rc" "$spawn_env_failed" "${SPAWN_R15_KEY-<unset>}"
fi
echo "P21_STDERR_ALIVE" >&2
exit 0
R15P21CHILD
chmod +x "$W/r15-p21-child.sh"
timeout 15 bash "$W/r15-p21-child.sh" reader "$pyfn" "$readfn" "$loadfn" "$R5/good.env" \
  > "$R5/reader.out" 2> "$R5/reader.err"
r15_eq 0 "$?" "R15-5 reader tight-FD child process exits 0 (guard handled inside)"
if grep -q '^P21_READER_RC=1 OUT=\[\] FOUND=\[0\] READER_LATCH=1$' "$R5/reader.out"; then
  r15_ok "R15-5 guarded reader returns 1, resets out/found and the caller latch=1"
else
  r15_bad "R15-5 reader result wrong: $(cat "$R5/reader.out")"
fi
if grep -q 'redirection error' "$R5/reader.err" && grep -q 'Invalid argument' "$R5/reader.err"; then
  r15_ok "R15-5 reader probe really hit the tight-FD redirection failure"
else
  r15_bad "R15-5 reader FD diagnostic absent: $(cat "$R5/reader.err")"
fi
if grep -q '^P21_STDERR_ALIVE$' "$R5/reader.err"; then
  r15_ok "R15-5 reader shell stderr stays alive after the guarded exec failure"
else
  r15_bad "R15-5 reader stderr not alive: $(cat "$R5/reader.err")"
fi
timeout 15 bash "$W/r15-p21-child.sh" loader "$pyfn" "$readfn" "$loadfn" "$R5/good.env" \
  > "$R5/loader.out" 2> "$R5/loader.err"
r15_eq 0 "$?" "R15-5 loader tight-FD child process exits 0 (guard handled inside)"
if grep -q '^P21_LOADER_RC=1 SPAWN_ENV_FAILED=1 KEY=\[<unset>\]$' "$R5/loader.out"; then
  r15_ok "R15-5 guarded loader returns 1, latches spawn_env_failed=1 and exports nothing"
else
  r15_bad "R15-5 loader result wrong: $(cat "$R5/loader.out")"
fi
if grep -q 'redirection error' "$R5/loader.err" && grep -q 'Invalid argument' "$R5/loader.err"; then
  r15_ok "R15-5 loader probe really hit the tight-FD redirection failure"
else
  r15_bad "R15-5 loader FD diagnostic absent: $(cat "$R5/loader.err")"
fi
if grep -q '^P21_STDERR_ALIVE$' "$R5/loader.err"; then
  r15_ok "R15-5 loader shell stderr stays alive after the guarded exec failure"
else
  r15_bad "R15-5 loader stderr not alive: $(cat "$R5/loader.err")"
fi

# === summary ===============================================================
if [ "$r15_fail" -ne 0 ]; then
  echo "r15-selftest: FAILURES above ($r15_fail), assertions run=$r15_n"
  exit 1
fi
echo "r15-selftest: all $r15_n R15 teeth passed (R15-1 rues rc3/rc1 classification; R15-2 five read sites + trap continuation; R15-3 whitespace creds; R15-4 byte-exact DB password x2 locales + conninfo + fails; R15-5 tight-FD guarded execs)"
R15SELF
check "R15 behavioral: R15-1..R15-5 Mac24 Codex High CR R14 closure teeth (110 assertions against the extracted real bodies plus whole-deploy.sh sourcing children: P1-1 rues rc3/rc1 classification + five restart read sites propagate || return with EXIT-trap continuation; P1-2 whitespace-only creds fail dump/exec/loader; P1-3 byte-exact DB password x2 locales + conninfo + four fails; P2-1 tight-FD guarded opens)" \
  bash "$r5_tmpd/r15-selftest.sh" "$r5_tmpd/r15-work" "$repo" "$r5_tmpd/r12-check-env-python.fn" "$r5_tmpd/r8-read.fn" "$r5_tmpd/r11-load-env.fn" "$r5_tmpd/r14-dbexec.fn"

# --- R15 static pins: P1-1 read_unit_env_setting classification + propagation
check "R15-P1-1 pin: the old [ ! -f ]/[ ! -r ] pre-skip is deleted from read_unit_env_setting" \
  bash -c '! grep -qF "if [ ! -f \"\$rues_file\" ] || [ ! -r \"\$rues_file\" ]; then continue; fi" "$1"' _ "$r10_deploy"
check "R15-P1-1 pin: read_unit_env_setting emits the exact fail-closed diagnostic format on reader rc!=3" \
  grep -qF 'deploy: precheck failed: cannot read %s from %s (reader exit %s)' "$r10_deploy"
check "R17-P1 pin: restart_legacy_rollback_units declares the pre_resolved latch with empty address out-vars plus rc" \
  grep -qF 'local pre_resolved=0 serve_addr="" gw_addr="" jev_addr="" rc' "$r10_deploy"
check "R17-P1 pin: a positional pre-resolved call sets pre_resolved=1 and adopts the three args via ${1-}/${2-}/${3-}" \
  bash -c 'grep -qF "if [ \"\$#\" -gt 0 ]; then" "$1" && grep -qF "pre_resolved=1" "$1" && grep -qF "serve_addr=\${1-}" "$1" && grep -qF "gw_addr=\${2-}" "$1" && grep -qF "jev_addr=\${3-}" "$1"' _ "$r10_deploy"
check "R17-P1 pin: the old unconditional empty-serve pre-read signature is gone (the read is now gated on pre_resolved=0)" \
  bash -c '! grep -qF "local serve_addr=\${1-} gw_addr=\${2-} jev_addr=\${3-} rc" "$1" && grep -qF "if [ \"\$pre_resolved\" -eq 0 ]; then" "$1"' _ "$r10_deploy"
r5_func_body restart_legacy_rollback_units "$r5_tmpd/r17-rbu-static.fn"
check "R17-P1 pin: within restart_legacy_rollback_units the three late reads are pre_resolved-gated and the three empty addrs fail closed" \
  bash -c '
    f="$1"
    grep -qF "elif [ -z \"\$serve_addr\" ]; then" "$f" || exit 1
    grep -qF "elif [ -z \"\$gw_addr\" ]; then" "$f" || exit 1
    grep -qF "elif [ -z \"\$jev_addr\" ]; then" "$f" || exit 1
    [ "$(grep -cF "read_unit_env_setting spawn-serve.service \"\$live/spawn.env\" SPAWN_SERVE_ADDRESS 127.0.0.1:8787 serve_addr || return" "$f")" -eq 1 ]
    [ "$(grep -cF "SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr || return" "$f")" -eq 1 ]
    [ "$(grep -cF "JEV_RELAY_ADDRESS 127.0.0.1:8790 jev_addr || return" "$f")" -eq 1 ]
    # Every read site is textually after the pre_resolved gate and the
    # positional branch never reaches a read when an addr is empty.
    gate=$(grep -nF "if [ \"\$pre_resolved\" -eq 0 ]; then" "$f" | head -1 | cut -d: -f1)
    sread=$(grep -nF "SPAWN_SERVE_ADDRESS 127.0.0.1:8787 serve_addr || return" "$f" | head -1 | cut -d: -f1)
    gwread=$(grep -nF "SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr || return" "$f" | head -1 | cut -d: -f1)
    jevread=$(grep -nF "JEV_RELAY_ADDRESS 127.0.0.1:8790 jev_addr || return" "$f" | head -1 | cut -d: -f1)
    [ -n "$gate" ] && [ -n "$sread" ] && [ -n "$gwread" ] && [ -n "$jevread" ]
    [ "$gate" -lt "$sread" ] && [ "$gate" -lt "$gwread" ] && [ "$gate" -lt "$jevread" ]
  ' _ "$r5_tmpd/r17-rbu-static.fn"
check "R17-P1 pin: whole-deploy read-site counts stay at three gateway reads and two jev reads (legacy pre-resolve + rollback fallback)" \
  bash -c '
    [ "$(grep -cF "SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr || return" "$1")" -eq 3 ]
    [ "$(grep -cF "JEV_RELAY_ADDRESS 127.0.0.1:8790 jev_addr || return" "$1")" -eq 2 ]
  ' _ "$r10_deploy"
check "R18-P1 pin: restart_legacy UNCONDITIONALLY pre-resolves serve/gw/jev before the bare stop and passes the three addrs to RBU (R17 carry contract deleted)" \
  bash -c '
    f="$1"
    grep -qF "read_unit_env_setting spawn-serve.service \"\$live/spawn.env\" SPAWN_SERVE_ADDRESS 127.0.0.1:8787 serve_addr || return" "$f" || exit 1
    grep -qF "gw_state=\$(unit_state spawn-node-gateway.service) || return" "$f" || exit 1
    grep -qF "jev_state=\$(unit_state spawn-jev-relay.service) || return" "$f" || exit 1
    grep -qF "\"\$gw_state\" != \"not-found inactive\"" "$f" || exit 1
    grep -qF "\"\$gw_state\" != \"not-found failed\"" "$f" || exit 1
    grep -qF "\"\$jev_state\" != \"not-found inactive\"" "$f" || exit 1
    grep -qF "\"\$jev_state\" != \"not-found failed\"" "$f" || exit 1
    grep -qF "stop_phase2_units_if_active || return" "$f" || exit 1
    grep -qF "restart_legacy_rollback_units \"\$serve_addr\" \"\$gw_addr\" \"\$jev_addr\" || return" "$f" || exit 1
    ! grep -qF "local rollback_needed=0" "$f" || exit 1
    ! grep -qF "stop_phase2_units_if_active \"\$rollback_needed\"" "$f" || exit 1
    ! grep -qF "    rollback_needed=1" "$f" || exit 1
  ' _ "$r10_deploy"
check "R18-P1 pin: the predicate has exactly one sample site (inside the stop) and the R17 elif/carry contract is gone" \
  bash -c '
    f="$1"
    [ "$(grep -cF "if phase2_rollback_needed; then" "$f")" -eq 1 ] || exit 1
    ! grep -qF "elif phase2_rollback_needed; then" "$f" || exit 1
    ! grep -qF "[ \"\$1\" != 1 ] || phase2_stopped=1" "$f" || exit 1
    ! grep -qF "stop_phase2_units_if_active \"\$rollback_needed\"" "$f" || exit 1
  ' _ "$r10_deploy"
r5_func_body stop_phase2_units_if_active "$r5_tmpd/r18-stop-static.fn"
check "R18-P1 pin: the real stop body samples once, writes the marker only on a true sample, and ALWAYS issues the edge trio + core pair with no early return" \
  bash -c '
    f="$1"
    [ "$(grep -cF "if phase2_rollback_needed; then" "$f")" -eq 1 ] || exit 1
    ! grep -qF "elif phase2_rollback_needed; then" "$f" || exit 1
    ! grep -qF "[ \"\$#\" -ge 1 ]" "$f" || exit 1
    ! grep -qxF "    return 0" "$f" || exit 1
    prn=$(grep -nF "if phase2_rollback_needed; then" "$f" | head -1 | cut -d: -f1)
    marker1=$(grep -nF "write_phase2_rollback_marker || return" "$f" | head -1 | cut -d: -f1)
    edge=$(grep -nF "stop_together spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service || return" "$f" | head -1 | cut -d: -f1)
    gwloop=$(grep -nF "for u in spawn-node-gw.service spawn-node-out.service; do" "$f" | head -1 | cut -d: -f1)
    ur=$(grep -nF "if unit_running \"\$u\"; then" "$f" | head -1 | cut -d: -f1)
    latch=$(grep -nF "if [ \"\$phase2_stopped\" != 1 ]; then" "$f" | head -1 | cut -d: -f1)
    marker2=$(grep -nF "write_phase2_rollback_marker || return" "$f" | tail -1 | cut -d: -f1)
    gwstop=$(grep -nF "systemctl --user stop \"\$u\" || return" "$f" | head -1 | cut -d: -f1)
    core=$(grep -nF "stop_together spawn-core.socket spawn-core.service || return" "$f" | head -1 | cut -d: -f1)
    [ -n "$prn" ] && [ -n "$marker1" ] && [ -n "$edge" ] && [ -n "$gwloop" ] && [ -n "$ur" ] && [ -n "$latch" ] && [ -n "$marker2" ] && [ -n "$gwstop" ] && [ -n "$core" ] || exit 1
    [ "$prn" -lt "$marker1" ] && [ "$marker1" -lt "$edge" ] && [ "$edge" -lt "$gwloop" ] || exit 1
    [ "$gwloop" -lt "$ur" ] && [ "$ur" -lt "$latch" ] && [ "$latch" -lt "$marker2" ] && [ "$marker2" -lt "$gwstop" ] && [ "$gwstop" -lt "$core" ] || exit 1
    [ "$(grep -cF "write_phase2_rollback_marker || return" "$f")" -eq 2 ] || exit 1
  ' _ "$r5_tmpd/r18-stop-static.fn"
check "R15-P1-1 pin: restart_go_uds initializes runtime/core/out vars and the edge/gw address out-vars" \
  grep -qF 'local runtime_dir core_sock out_sock edge_addr="" gw_addr=""' "$r10_deploy"
check "R15-P1-1 pin: legacy spawn-serve read propagates failure with || return" \
  grep -qF 'SPAWN_SERVE_ADDRESS 127.0.0.1:8787 serve_addr || return' "$r10_deploy"
check "R15-P1-1 pin: legacy spawn-jev-relay read propagates failure with || return" \
  grep -qF 'JEV_RELAY_ADDRESS 127.0.0.1:8790 jev_addr || return' "$r10_deploy"
check "R15-P1-1 pin: go spawn-node-edge read propagates failure with || return" \
  grep -qF 'SPAWN_SERVE_ADDRESS 127.0.0.1:8787 edge_addr || return' "$r10_deploy"
check "R15-P1-1/R16-P1-1 pin: all THREE gateway listen read sites (legacy pre-resolve, rollback fallback, go cutover pre-resolve) carry the gw_addr || return suffix" \
  bash -c 'n=$(grep -cF "SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr || return" "$1"); [ "$n" -eq 3 ]' _ "$r10_deploy"
r5_func_body restart_go_uds "$r5_tmpd/r16-go-uds.fn"
check "R16-P1-1 pin: restart_go_uds resolves edge/gw addresses BEFORE spawn-core restart, the marker and the legacy stops; the late duplicate reads are gone" \
  bash -c '
    f="$1"
    pre=$(grep -nF "read_unit_env_setting spawn-node-edge.service \"\$(node_edge_env_path)\" SPAWN_SERVE_ADDRESS 127.0.0.1:8787 edge_addr || return" "$f" | head -1 | cut -d: -f1)
    gwpre=$(grep -nF "SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr || return" "$f" | head -1 | cut -d: -f1)
    core=$(grep -nF "systemctl --user restart spawn-core.service || return" "$f" | head -1 | cut -d: -f1)
    marker=$(grep -nF "write_phase2_rollback_marker || return" "$f" | head -1 | cut -d: -f1)
    stopserve=$(grep -nF "stop_together spawn-serve.socket spawn-serve.service || return" "$f" | head -1 | cut -d: -f1)
    [ -n "$pre" ] && [ -n "$gwpre" ] && [ -n "$core" ] && [ -n "$marker" ] && [ -n "$stopserve" ]
    [ "$pre" -lt "$core" ] && [ "$gwpre" -lt "$core" ] && [ "$pre" -lt "$marker" ] && [ "$gwpre" -lt "$marker" ]
    [ "$pre" -lt "$stopserve" ] && [ "$gwpre" -lt "$stopserve" ]
    [ "$(grep -cF "SPAWN_SERVE_ADDRESS 127.0.0.1:8787 edge_addr || return" "$f")" -eq 1 ]
    [ "$(grep -cF "SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr || return" "$f")" -eq 1 ]
  ' _ "$r5_tmpd/r16-go-uds.fn"
r5_func_body restart_legacy "$r5_tmpd/r18-legacy-static.fn"
check "R18-P1 pin: restart_legacy orders unconditional serve/gw/jev resolution (with the two not-found state skips) BEFORE the bare stop, then the legacy trio, then the positional RBU call" \
  bash -c '
    f="$1"
    pre_serve=$(grep -nF "SPAWN_SERVE_ADDRESS 127.0.0.1:8787 serve_addr || return" "$f" | head -1 | cut -d: -f1)
    gwstate=$(grep -nF "gw_state=\$(unit_state spawn-node-gateway.service) || return" "$f" | head -1 | cut -d: -f1)
    gwpre=$(grep -nF "SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr || return" "$f" | head -1 | cut -d: -f1)
    jevstate=$(grep -nF "jev_state=\$(unit_state spawn-jev-relay.service) || return" "$f" | head -1 | cut -d: -f1)
    jevpre=$(grep -nF "JEV_RELAY_ADDRESS 127.0.0.1:8790 jev_addr || return" "$f" | head -1 | cut -d: -f1)
    stop=$(grep -nF "stop_phase2_units_if_active || return" "$f" | head -1 | cut -d: -f1)
    loop=$(grep -nF "systemctl --user restart spawn-loop spawn-integrate spawn-serve || return" "$f" | head -1 | cut -d: -f1)
    rb=$(grep -nF "restart_legacy_rollback_units \"\$serve_addr\" \"\$gw_addr\" \"\$jev_addr\" || return" "$f" | head -1 | cut -d: -f1)
    [ -n "$pre_serve" ] && [ -n "$gwstate" ] && [ -n "$gwpre" ] && [ -n "$jevstate" ] && [ -n "$jevpre" ] && [ -n "$stop" ] && [ -n "$loop" ] && [ -n "$rb" ] || exit 1
    # R18: restart_legacy no longer samples the predicate or carries a decision.
    [ "$(grep -cF "phase2_rollback_needed" "$f")" -eq 0 ] || exit 1
    [ "$(grep -cF "rollback_needed" "$f")" -eq 0 ] || exit 1
    # Exact order: serve read -> gw state -> gw read -> jev state -> jev read
    # -> bare stop -> legacy trio restart -> positional RBU call.
    [ "$pre_serve" -lt "$gwstate" ] && [ "$gwstate" -lt "$gwpre" ] && [ "$gwpre" -lt "$jevstate" ] || exit 1
    [ "$jevstate" -lt "$jevpre" ] && [ "$jevpre" -lt "$stop" ] || exit 1
    [ "$stop" -lt "$loop" ] && [ "$loop" -lt "$rb" ] || exit 1
  ' _ "$r5_tmpd/r18-legacy-static.fn"
check "R15-P1-1 pin: the rues caller captures rues_rc, maps rc3 to continue and returns 1 otherwise" \
  bash -c 'grep -qF "local rues_rc=\$?" "$1" && grep -qF "if [ \"\$rues_rc\" -eq 3 ]; then continue; fi" "$1" && grep -qF "return 1" "$1"' _ "$r10_deploy"

# --- R15 static pins: P1-2 unified whitespace/blank DB-source gate --------
check "R15-P1-2 pin: resolve_deploy_pairs resolves the winning source once (credential secret or file URL)" \
  grep -qF 'db_source = secret if cred_status == "ok" else db_url' "$r5_tmpd/r12-check-env-python.fn"
check "R15-P1-2 pin: one non-blank gate rejects None and whitespace-only sources on BOTH branches" \
  grep -qF 'if db_source is None or not db_source.strip():' "$r5_tmpd/r12-check-env-python.fn"
check "R15-P1-2 pin: credential load status err still returns None before any source resolution" \
  bash -c 'grep -qF "cred_status, secret = load_credential_secret(cred_dir)" "$1" && grep -qF "if cred_status == \"err\":" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"

# --- R15 static pins: P1-3 byte-exact DB password path ---------------------
check "R15-P1-3/R16-P1-2 pin: _pg_unquote_bytes recovers POSIX bytes via os.fsencode then unquote_to_bytes and rejects decoded NUL" \
  bash -c 'grep -qF "def _pg_unquote_bytes(raw):" "$1" && grep -qF "urllib.parse.unquote_to_bytes(os.fsencode(raw))" "$1" && grep -qF "if b\"\x00\" in dec:" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R15-P1-3/R16-P1-2 pin: URI query keys are fsencode-recovered then byte-decoded; exact password captured; case variants fail closed" \
  bash -c 'grep -qF "k_bytes = urllib.parse.unquote_to_bytes(os.fsencode(k_raw))" "$1" && grep -qF "if k_bytes == b\"password\":" "$1" && grep -qF "if k_bytes.lower() == b\"password\":" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R15-P1-3 pin: conninfo password crosses to bytes via os.fsencode" \
  grep -qF 'pg_pass_bytes = os.fsencode(pg_pass) if pg_pass is not None else None' "$r5_tmpd/r12-check-env-python.fn"
check "R15-P1-3 pin: mode_db_exec builds the bytes env, 10s timeout, set/pop PGPASSWORD and execvpe with -w -d" \
  bash -c 'grep -qF "envb = dict(os.environb)" "$1" && grep -qF "envb[b\"PGCONNECT_TIMEOUT\"] = b\"10\"" "$1" && grep -qF "envb[b\"PGPASSWORD\"] = pg_pass" "$1" && grep -qF "envb.pop(b\"PGPASSWORD\", None)" "$1" && grep -qF "os.execvpe(cmd[0], cmd + [\"-w\", \"-d\", clean_url], envb)" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"
check "R15-P1-3 pin: the old str round-trip _pg_unquote, unquote(raw) and env[\"PGPASSWORD\"] assignment are gone" \
  bash -c '! grep -qF "def _pg_unquote(" "$1" && ! grep -qF "urllib.parse.unquote(raw)" "$1" && ! grep -qF "env[\"PGPASSWORD\"] = pg_pass" "$1"' _ "$r5_tmpd/r12-check-env-python.fn"

# --- R15 static pins: P2-1 guarded dynamic-FD opens ------------------------
check "R15-P2-1 pin: reader declares _rev_fd/_rev_pid and guards the dynamic-FD open with if ! exec" \
  bash -c 'grep -qF "local _rev_fd=\"\" _rev_pid=\"\"" "$1" && grep -qF "if ! exec {_rev_fd}< <(checked_env_python --get \"\$file\" \"\$key\" 2>/dev/null); then" "$1" && grep -qF "_rev_pid=\$!" "$1"' _ "$r10_deploy"
check "R15-P2-1 pin: loader declares _lce_fd/_lce_pid/_lce_rc/_lce_read_ok and guards its dump open" \
  bash -c 'grep -qF "local _lce_fd=\"\" _lce_pid=\"\" _lce_rc=0 _lce_read_ok=1" "$1" && grep -qF "if ! exec {_lce_fd}< <(checked_env_python --dump \"\$_lce_file\" 2>/dev/null); then" "$1" && grep -qF "_lce_pid=\$!" "$1"' _ "$r10_deploy"
check "R15-P2-1 pin: neither guarded producer line has a second outer 2>/dev/null after the process substitution" \
  bash -c '! grep -qF "--get \"\$file\" \"\$key\") 2>/dev/null" "$1" && ! grep -qF "--dump \"\$_lce_file\") 2>/dev/null" "$1"' _ "$r10_deploy"

# --- R15 static pins: P2-2 README honest parity/stricter-guard documentation
check "R15-P2-2 README pin: Round 15 closure banner, the 110-assertion suite and R15-1..R15-5 teeth map" \
  bash -c 'grep -qF "Round 15 (Mac24 Codex High CR R14 closure)" "$1" && grep -qF "110-assertion" "$1" && grep -qF "R15-1..R15-5" "$1"' _ "$r10_readme"
check "R15-P2-2 README pin: Rust parity reference config.rs:26-85 with two-step symlink_metadata/fs::read and no caps" \
  bash -c 'n=$(grep -cF "crates/spawn-cli/src/config.rs:26-85" "$1"); [ "$n" -ge 2 ] && grep -qF "symlink_metadata" "$1" && grep -qF "fs::read" "$1" && grep -qF "64 KiB" "$1" && grep -qF "1 MiB" "$1"' _ "$r10_readme"
check "R15-P2-2 README pin: P1-1 exact diagnostic and both guarded-exec shapes with producer PIDs are documented" \
  bash -c 'grep -qF "deploy: precheck failed: cannot read <key> from <file> (reader exit <rc>)" "$1" && grep -qF "if ! exec {_rev_fd}<" "$1" && grep -qF "if ! exec {_lce_fd}<" "$1" && grep -qF "_rev_pid=\$!" "$1" && grep -qF "_lce_pid=\$!" "$1"' _ "$r10_readme"
check "R15-P2-2 README pin: P1-2 whitespace credential examples and the deliberate db_source.strip() tightening are documented" \
  bash -c 'grep -qF "db_source.strip()" "$1" && grep -qF "\"   \n\"" "$1" && grep -qF "\"\t \n\"" "$1" && grep -qF "spawn_env_failed=1" "$1"' _ "$r10_readme"
check "R15-P2-2 README pin: P1-3 byte fidelity, C locale, U+FFFD bytes and %50assword rejection are documented" \
  bash -c 'grep -qF "unquote_to_bytes" "$1" && grep -qF "os.environb" "$1" && grep -qF "LC_ALL=C PYTHONCOERCECLOCALE=0" "$1" && grep -qF "ff 80 2b 61 26 62" "$1" && grep -qF "ef bf bd" "$1" && grep -qF "%50assword" "$1"' _ "$r10_readme"
check "R15-P2-2 README pin: P2-1 tight-FD ulimit tooth and the exact shell diagnostic are documented" \
  bash -c 'grep -qF "ulimit -n 10" "$1" && grep -qF "redirection error: cannot duplicate fd" "$1"' _ "$r10_readme"
check "R15-P2-2 README pin: stricter single-FD O_NOFOLLOW/fstat guards are contrasted with the Rust parity contract" \
  bash -c 'grep -qF "O_RDONLY|O_NONBLOCK|O_NOFOLLOW" "$1" && grep -qF "S_ISREG" "$1" && grep -qF "strictly stricter" "$1"' _ "$r10_readme"

# === R16: Mac24 Codex High CR R15 closure (P1-1 ordering x2, P1-2 bytes, P2-1 README) ===
# The R16 suite is embedded verbatim in the quoted R16SELF heredoc and runs
# against the SAME extracted real function bodies as the R15 pins plus whole
# deploy/deploy.sh sourcing children for the restart ordering chain.
cat > "$r5_tmpd/r16-selftest.sh" <<'R16SELF'
#!/bin/bash
# R16 teeth — permanent closure of Mac24 Codex High CR R15 on parent 56c70dfd.
#   R16-1 P1-1 restart_legacy / restart_go_uds resolve every readiness
#         address BEFORE stopping serving fronts, starting spawn-core,
#         writing the rollback marker or restarting the legacy trio. Bad
#         EnvironmentFiles abort side-effect-free; the exact not-found
#         gateway/jev states skip their reads and stay unblocked; the
#         all-good arms use the pre-resolved DISTINCT addresses in waits.
#   R16-2 P1-2 literal UTF-8 "cafe" with e-acute (63 61 66 c3 a9) plus
#         %ff%80 and a literal '+' reaches os.environb[b"PGPASSWORD"] as
#         636166c3a9ff802b31 (never the double-encoded c383c2a9) for both
#         userinfo and ?password= under ambient UTF-8 and under
#         LC_ALL=C PYTHONCOERCECLOCALE=0, plus a genuine
#         LC_ALL=en_US.iso885915 extracted-engine tooth on the real
#         _pg_unquote_bytes / parse_db_uri.
#   R16-3 P2-1 README reconciliation is asserted by the outer R16 pins.
set -u
set +e
work=${1:?usage: r16-selftest.sh <work> <repo> <py.fn> <dbexec.fn>}
repo=${2:?}
pyfn=${3:?}
dbexecfn=${4:?}
W=$work
mkdir -p "$W"
r16_fail=0
r16_n=0
r16_ok() { r16_n=$((r16_n + 1)); printf 'r16-selftest ok %03d: %s\n' "$r16_n" "$1"; }
r16_bad() { r16_fail=$((r16_fail + 1)); printf 'r16-selftest FAIL: %s\n' "$1"; }
r16_eq() {
  if [ "$1" = "$2" ]; then r16_ok "$3"; else r16_bad "$3 (expected [$1] got [$2])"; fi
}
r16_py_assert() {
  local label=$1 py=$2
  shift 2
  local out rc=0
  out=$(python3 -I "$py" "$@" 2>&1) || rc=$?
  if [ "$rc" -eq 0 ]; then r16_ok "$label"; else r16_bad "$label: $out"; fi
}
echo "r16-selftest: start uid=$(id -u) ambient LC_ALL=${LC_ALL-<unset>} LANG=${LANG-<unset>} bash=$BASH_VERSION"
# shellcheck disable=SC1090
. "$pyfn"
# shellcheck disable=SC1090
. "$dbexecfn"
unset PGPASSWORD PGHOST PGHOSTADDR PGPORT PGUSER PGDATABASE PGPASSFILE PGOPTIONS PGSERVICE \
  SPAWN_DATABASE_URL DATABASE_URL CREDENTIALS_DIRECTORY LC_ALL PYTHONCOERCECLOCALE 2>/dev/null || true

# === R16-1: pre-stop address resolution ordering children ==================
R=$W/r16-order
mkdir -p "$R/live"
printf 'SPAWN_SERVE_ADDRESS=127.0.0.1:8801\n' > "$R/good-serve.env"; chmod 600 "$R/good-serve.env"
printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:8812\n' > "$R/good-gw.env"; chmod 600 "$R/good-gw.env"
printf 'JEV_RELAY_ADDRESS=127.0.0.1:8813\n' > "$R/good-jev.env"; chmod 600 "$R/good-jev.env"
printf 'SPAWN_SERVE_ADDRESS=127.0.0.1:8811\n' > "$R/good-edge.env"; chmod 600 "$R/good-edge.env"
printf 'SPAWN_SERVE_ADDRESS=127.0.0.1:9901\n' > "$R/unread-serve.env"; chmod 000 "$R/unread-serve.env"
printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:9902\n' > "$R/unread-gw.env"; chmod 000 "$R/unread-gw.env"
printf 'JEV_RELAY_ADDRESS=127.0.0.1:9903\n' > "$R/unread-jev.env"; chmod 000 "$R/unread-jev.env"
printf 'SPAWN_SERVE_ADDRESS=127.0.0.1:9904\n' > "$R/unread-edge.env"; chmod 000 "$R/unread-edge.env"
printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:9905\n' > "$R/unread-gw2.env"; chmod 000 "$R/unread-gw2.env"
r16_mkunit() { # <scen> <unit-name> <env-file>
  mkdir -p "$R/units-$1"
  printf '[Service]\nEnvironmentFile=%s\n' "$3" > "$R/units-$1/$2"
}
# leg-serve-bad: marker present; the FIRST legacy pre-resolve (serve) fails.
r16_mkunit leg-serve-bad spawn-serve.service "$R/unread-serve.env"
r16_mkunit leg-serve-bad spawn-node-gateway.service "$R/good-gw.env"
r16_mkunit leg-serve-bad spawn-jev-relay.service "$R/good-jev.env"
# leg-gw-bad: serve good; gateway state loaded/active; its env file unreadable.
r16_mkunit leg-gw-bad spawn-serve.service "$R/good-serve.env"
r16_mkunit leg-gw-bad spawn-node-gateway.service "$R/unread-gw.env"
r16_mkunit leg-gw-bad spawn-jev-relay.service "$R/good-jev.env"
mkdir -p "$R/state-leg-gw-bad"
printf 'loaded' > "$R/state-leg-gw-bad/spawn-node-gateway.service.load"
printf 'active' > "$R/state-leg-gw-bad/spawn-node-gateway.service.active"
# leg-jev-bad: gateway state is not-found (no state files) even though a BAD
# gateway unit/env exists — the not-found skip must avoid reading it; jev fails.
r16_mkunit leg-jev-bad spawn-serve.service "$R/good-serve.env"
r16_mkunit leg-jev-bad spawn-node-gateway.service "$R/unread-gw.env"
r16_mkunit leg-jev-bad spawn-jev-relay.service "$R/unread-jev.env"
mkdir -p "$R/state-leg-jev-bad"
printf 'loaded' > "$R/state-leg-jev-bad/spawn-jev-relay.service.load"
printf 'active' > "$R/state-leg-jev-bad/spawn-jev-relay.service.active"
# leg-absent-ok: marker + good serve only; gw/jev uninstalled -> rc5 skip, rc0.
r16_mkunit leg-absent-ok spawn-serve.service "$R/good-serve.env"
# go-edge-bad: no marker; the FIRST go pre-resolve (edge) fails.
r16_mkunit go-edge-bad spawn-node-edge.service "$R/unread-edge.env"
r16_mkunit go-edge-bad spawn-node-gw.service "$R/good-gw.env"
# go-gw-bad: edge good (distinct 8811); the second go pre-resolve (gw) fails.
r16_mkunit go-gw-bad spawn-node-edge.service "$R/good-edge.env"
r16_mkunit go-gw-bad spawn-node-gw.service "$R/unread-gw2.env"
# gook: all reads good at distinct ports; core is installed so its single
# restart mock returns 0; every wait must use the pre-resolved addresses.
r16_mkunit gook spawn-node-edge.service "$R/good-edge.env"
r16_mkunit gook spawn-node-gw.service "$R/good-gw.env"
mkdir -p "$R/state-gook"
printf 'loaded' > "$R/state-gook/spawn-core.service.load"
printf 'active' > "$R/state-gook/spawn-core.service.active"
cat > "$W/r16-order-child.sh" <<'R16ORDERCHILD'
#!/bin/bash
# One R16-1 ordering scenario. Sources the REAL deploy/deploy.sh and calls
# restart_legacy / restart_go_uds with a state-aware mock systemctl. Every
# systemctl call is traced; `show` answers from <R>/state-<scen>/<unit>.{load,active}
# (absent -> not-found/inactive); a single-unit restart with no state file
# returns 5 like a real "Unit not found".
set -u
REPO=$1; R=$2; SCEN=$3
cd "$REPO" || exit 98
export SPAWN_UNIT_DIR="$R/units-$SCEN"
export HOME="$R/home" XDG_CONFIG_HOME="$R/home/.config"
export SPAWN_LIVE="$R/live"
export SPAWN_NODE_EDGE_ENV="$R/node-edge.env"
mkdir -p "$SPAWN_UNIT_DIR" "$HOME" "$SPAWN_LIVE"
TRACE="$R/trace-$SCEN"
: > "$TRACE"
# shellcheck disable=SC1090
. "$REPO/deploy/deploy.sh" >/dev/null 2>&1 || { echo "R16_ORDER_SOURCE_FAIL"; exit 99; }
set +e -u
core_sock_timeout_secs=1
R16_STATE="$R/state-$SCEN"
systemctl() {
  printf 'systemctl %s\n' "$*" >> "$TRACE"
  local sub="" prop="" unit="" a
  for a in "$@"; do
    case "$a" in
      --user) ;;
      show|restart|stop) [ -z "$sub" ] && sub=$a ;;
      --property=*) prop=${a#--property=} ;;
      --value) ;;
      *) unit=$a ;;
    esac
  done
  case "$sub" in
    show)
      if [ "$prop" = LoadState ]; then
        if [ -f "$R16_STATE/$unit.load" ]; then cat "$R16_STATE/$unit.load"; else printf 'not-found\n'; fi
      else
        if [ -f "$R16_STATE/$unit.active" ]; then cat "$R16_STATE/$unit.active"; else printf 'inactive\n'; fi
      fi
      return 0 ;;
    restart)
      if [ "$#" -eq 3 ] && [ ! -f "$R16_STATE/$unit.load" ]; then return 5; fi
      return 0 ;;
    stop) return 0 ;;
    *) return 0 ;;
  esac
}
wait_for_unit_http_ready() { printf 'wait-http %s\n' "$*" >> "$TRACE"; return 0; }
wait_for_unit_uds_ready() { printf 'wait-uds %s\n' "$*" >> "$TRACE"; return 0; }
restart_if_installed() { printf 'restart-if-installed %s\n' "$*" >> "$TRACE"; return 0; }
sync_node_edge_env() { printf 'sync-node-edge\n' >> "$TRACE"; return 0; }
say() { :; }
die() { printf 'DIE %s\n' "$*" >&2; return 1; }
rc=0
case "$SCEN" in
  leg-*) restart_legacy || rc=$? ;;
  go-*|gook) restart_go_uds || rc=$? ;;
  *) echo "R16_ORDER_BAD_SCEN $SCEN"; exit 97 ;;
esac
printf 'R16_ORDER_RC=%s\n' "$rc"
exit "$rc"
R16ORDERCHILD
chmod +x "$W/r16-order-child.sh"
r16_trace_has() {
  if grep -qF "$2" "$R/trace-$1" 2>/dev/null; then r16_ok "$3"; else r16_bad "$3: trace=$(cat "$R/trace-$1" 2>/dev/null)"; fi
}
r16_trace_absent() {
  if ! grep -qF "$2" "$R/trace-$1" 2>/dev/null; then r16_ok "$3"; else r16_bad "$3: unexpected trace line matching [$2]: $(grep -F "$2" "$R/trace-$1" 2>/dev/null)"; fi
}
r16_err_has() {
  if grep -qF "$2" "$R/$1.err" 2>/dev/null; then r16_ok "$3"; else r16_bad "$3: stderr=$(cat "$R/$1.err" 2>/dev/null)"; fi
}
r16_err_absent() {
  if ! grep -qF "$2" "$R/$1.err" 2>/dev/null; then r16_ok "$3"; else r16_bad "$3: unexpected stderr matching [$2]: $(grep -F "$2" "$R/$1.err" 2>/dev/null)"; fi
}
for scen in leg-serve-bad leg-gw-bad leg-jev-bad leg-absent-ok go-edge-bad go-gw-bad gook; do
  case "$scen" in
    leg-*) printf 'PREEXISTING\n' > "$R/live/phase2-rollback.pending" ;;
    go-*) rm -f "$R/live/phase2-rollback.pending" ;;
  esac
  want_rc=1
  case "$scen" in leg-absent-ok|gook) want_rc=0 ;; esac
  timeout 30 bash "$W/r16-order-child.sh" "$repo" "$R" "$scen" \
    > "$R/$scen.out" 2> "$R/$scen.err"
  r16_src=$?
  r16_eq "$want_rc" "$r16_src" "R16-1 $scen child exit code $want_rc"
  r16_eq "R16_ORDER_RC=$want_rc" "$(grep '^R16_ORDER_RC=' "$R/$scen.out" | head -1)" "R16-1 $scen reports R16_ORDER_RC=$want_rc"
  if grep -q 'unbound variable' "$R/$scen.err"; then
    r16_bad "R16-1 $scen nounset abort under set +e -u: $(cat "$R/$scen.err")"
  else
    r16_ok "R16-1 $scen no nounset abort under set +e -u"
  fi
  # The marker path is one shared file on disk, so assert its state HERE,
  # immediately after this child exits: the next scenario rewrites/removes it
  # before the post-loop trace/err assertions run.
  r16_m="$R/live/phase2-rollback.pending"
  case "$scen" in
    leg-serve-bad|leg-gw-bad|leg-jev-bad)
      r16_eq PREEXISTING "$(cat "$r16_m" 2>/dev/null)" \
        "R16-1 $scen pre-existing marker content untouched (no rewrite/truncate/remove)"
      ;;
    *)
      if [ ! -e "$r16_m" ]; then
        r16_ok "R16-1 $scen rollback marker absent after the child"
      else
        r16_bad "R16-1 $scen marker unexpectedly exists with content [$(cat "$r16_m" 2>/dev/null)]"
      fi
      ;;
  esac
done
r16_err_has leg-serve-bad "deploy: precheck failed: cannot read SPAWN_SERVE_ADDRESS from $R/unread-serve.env (reader exit 1)" \
  "R16-1 leg-serve-bad exact serve diagnostic"
r16_trace_absent leg-serve-bad "systemctl --user stop" "R16-1 leg-serve-bad zero Phase 2 stops before the bad read"
r16_trace_absent leg-serve-bad "systemctl --user restart spawn-loop" "R16-1 leg-serve-bad spawn-loop/integrate/serve never restarted"
r16_err_has leg-gw-bad "deploy: precheck failed: cannot read SPAWN_NODE_GATEWAY_LISTEN from $R/unread-gw.env (reader exit 1)" \
  "R16-1 leg-gw-bad exact gateway diagnostic"
r16_trace_has leg-gw-bad "systemctl --user show --property=LoadState --value spawn-node-gateway.service" \
  "R16-1 leg-gw-bad gateway unit state sampled before its address read"
r16_trace_absent leg-gw-bad "systemctl --user stop" "R16-1 leg-gw-bad zero Phase 2 stops"
r16_trace_absent leg-gw-bad "systemctl --user restart spawn-loop" "R16-1 leg-gw-bad legacy trio never restarted"
r16_err_has leg-jev-bad "deploy: precheck failed: cannot read JEV_RELAY_ADDRESS from $R/unread-jev.env (reader exit 1)" \
  "R16-1 leg-jev-bad exact jev diagnostic"
r16_trace_has leg-jev-bad "systemctl --user show --property=LoadState --value spawn-jev-relay.service" \
  "R16-1 leg-jev-bad jev unit state sampled before its address read"
r16_trace_has leg-jev-bad "systemctl --user show --property=LoadState --value spawn-node-gateway.service" \
  "R16-1 leg-jev-bad not-found gateway state is still sampled"
r16_err_absent leg-jev-bad "unread-gw.env" "R16-1 leg-jev-bad the not-found gateway's bad EnvironmentFile is never read"
r16_trace_absent leg-jev-bad "systemctl --user stop" "R16-1 leg-jev-bad zero Phase 2 stops"
r16_trace_absent leg-jev-bad "systemctl --user restart spawn-loop" "R16-1 leg-jev-bad legacy trio never restarted"
r16_trace_has leg-absent-ok "systemctl --user restart spawn-loop spawn-integrate spawn-serve" \
  "R16-1 leg-absent-ok legacy trio restarted after clean pre-resolve"
r16_trace_has leg-absent-ok "systemctl --user restart spawn-node-gateway.service" \
  "R16-1 leg-absent-ok rollback restarts the uninstalled gateway (mock rc5 skip)"
r16_trace_has leg-absent-ok "systemctl --user restart spawn-jev-relay.service" \
  "R16-1 leg-absent-ok rollback restarts the uninstalled jev (mock rc5 skip)"
r16_trace_has leg-absent-ok "restart-if-installed spawn-node-gateway.path" \
  "R16-1 leg-absent-ok gateway path watcher step reached"
r16_trace_has leg-absent-ok "restart-if-installed spawn-jev-relay.path" \
  "R16-1 leg-absent-ok jev path watcher step reached"
r16_trace_absent leg-absent-ok "systemctl --user stop" "R16-1 leg-absent-ok no Phase 2 stop (nothing running/installed)"
r16_err_has go-edge-bad "deploy: precheck failed: cannot read SPAWN_SERVE_ADDRESS from $R/unread-edge.env (reader exit 1)" \
  "R16-1 go-edge-bad exact edge diagnostic at the relocated pre-resolve"
r16_trace_has go-edge-bad "sync-node-edge" "R16-1 go-edge-bad sync_node_edge_env ran first"
r16_trace_absent go-edge-bad "systemctl --user restart spawn-core.service" "R16-1 go-edge-bad spawn-core never started"
r16_trace_absent go-edge-bad "systemctl --user stop" "R16-1 go-edge-bad no legacy/Phase2 front stopped"
r16_err_has go-gw-bad "deploy: precheck failed: cannot read SPAWN_NODE_GATEWAY_LISTEN from $R/unread-gw2.env (reader exit 1)" \
  "R16-1 go-gw-bad exact gw diagnostic at the relocated second pre-resolve"
r16_trace_absent go-gw-bad "systemctl --user restart spawn-core.service" "R16-1 go-gw-bad spawn-core never started"
r16_trace_absent go-gw-bad "systemctl --user stop" "R16-1 go-gw-bad no front stopped"
r16_trace_has gook "wait-http spawn-node-edge.service 127.0.0.1:8811 / 1" \
  "R16-1 gook edge wait uses the PRE-RESOLVED distinct address 8811"
r16_trace_has gook "wait-http spawn-node-gw.service 127.0.0.1:8812 / 1" \
  "R16-1 gook gw wait uses the PRE-RESOLVED distinct address 8812"
r16_trace_has gook "systemctl --user restart spawn-core.service" "R16-1 gook cutover starts spawn-core after clean reads"
r16_trace_has gook "systemctl --user restart spawn-node-edge.service spawn-node-gw.service spawn-node-out.service" \
  "R16-1 gook cutover restarts the three Go fronts"
for f in "$R"/unread-*.env; do chmod 600 "$f" 2>/dev/null || true; done

# === R16-2: literal non-UTF-8 byte fidelity through the real --db-exec ====
cat > "$W/r16-byterec.py" <<'R16REC'
import os
import sys

out = sys.argv[1]
pw = os.environb.get(b"PGPASSWORD", b"")
with open(out, "wb") as f:
    f.write(b"PWD\0" + pw + b"\0")
R16REC
cat > "$W/r16-bytecheck.py" <<'R16CHK'
import sys

envf, want_hex = sys.argv[1], sys.argv[2]
raw = open(envf, "rb").read()
parts = raw.split(b"\0")
assert parts[0] == b"PWD", parts[:1]
got = parts[1]
want = bytes.fromhex(want_hex)
assert got == want, "pw=%s want=%s" % (got.hex(), want_hex)
assert b"\xc3\x83\xc2\xa9" not in got, "double-encoded c383c2a9 in password"
assert b"\xef\xbf\xbd" not in raw, "U+FFFD replacement bytes in env"
print("R16-BYTE ok pw=%s" % got.hex())
R16CHK
r16_byte_case() { # <label> <url> <want-hex>
  local label=$1 url=$2 wanthex=$3 loc tag bin rc
  for loc in ambient c; do
    tag="$label/$loc"
    bin="$W/r16-2-$label-$loc.bin"
    rm -f "$bin"
    export SPAWN_DATABASE_URL="$url"
    if [ "$loc" = c ]; then
      export LC_ALL=C PYTHONCOERCECLOCALE=0
    else
      unset LC_ALL PYTHONCOERCECLOCALE
    fi
    rc=0
    deploy_with_db /usr/bin/python3 "$W/r16-byterec.py" "$bin" \
      > "$W/r16-2-$label-$loc.out" 2> "$W/r16-2-$label-$loc.err" || rc=$?
    unset LC_ALL PYTHONCOERCECLOCALE SPAWN_DATABASE_URL
    r16_eq 0 "$rc" "R16-2 $tag deploy_with_db rc0"
    if [ ! -s "$bin" ]; then
      r16_bad "R16-2 $tag recorder output missing; stderr=$(cat "$W/r16-2-$label-$loc.err" 2>/dev/null)"
    else
      r16_py_assert "$tag child os.environb PGPASSWORD exact $wanthex (literal c3a9 + %ff%80 + literal +)" \
        "$W/r16-bytecheck.py" "$bin" "$wanthex"
    fi
  done
}
r16_e=$'\xc3\xa9'
r16_want=636166c3a9ff802b31
r16_byte_case U1-userinfo \
  "postgres://r16u:caf${r16_e}%ff%80+1@127.0.0.1:56460/r16db" "$r16_want"
r16_byte_case U2-query \
  "postgres://r16u@127.0.0.1:56460/r16db?password=caf${r16_e}%ff%80+1" "$r16_want"

# Explicit Latin-1/ISO-8859 filesystem-encoding tooth on the EXTRACTED REAL
# engine functions, run under a genuine ISO-8859 locale so os.fsencode uses
# the 1:1 byte codec and reverses the locale decode of literal c3 a9.
awk '/<<.PY.$/{on=1;next} on && $0=="PY"{exit} on{print}' "$repo/deploy/deploy.sh" > "$W/r16-engine.py"
if grep -qF 'urllib.parse.unquote_to_bytes(os.fsencode(raw))' "$W/r16-engine.py" \
   && grep -qF 'urllib.parse.unquote_to_bytes(os.fsencode(k_raw))' "$W/r16-engine.py"; then
  r16_ok "R16-2 extracted real Python engine contains both R16 os.fsencode fixes"
else
  r16_bad "R16-2 extracted engine missing the os.fsencode fixes"
fi
cat > "$W/r16-latin1-check.py" <<'R16L1'
#!/usr/bin/env python3
# R16 P1-2 extracted-function tooth (ASCII-only source; bytes via hex).
# Loads the REAL checked_env_python engine body extracted from deploy.sh and
# exercises _pg_unquote_bytes / parse_db_uri with the exact POSIX byte
# scenario: literal UTF-8 "cafe" with e-acute = c3 a9, then %ff%80 + literal
# '+' (2b) and '1'. Run under LC_ALL=en_US.iso885915 so the filesystem
# encoding is iso8859-15 (1:1 byte map); the fixed engine recovers the exact
# bytes via os.fsencode BEFORE percent-decoding.
import sys

engine_path = sys.argv[1]
src = open(engine_path, "rb").read().decode("utf-8")
ns = {"__name__": "r16_engine_under_test"}
_old_argv = sys.argv
sys.argv = [engine_path]
try:
    exec(compile(src, engine_path, "exec"), ns)
except SystemExit:
    pass
finally:
    sys.argv = _old_argv

pg = ns["_pg_unquote_bytes"]
pdu = ns["parse_db_uri"]

WANT = bytes.fromhex("636166c3a9ff802b31")
BUGGY = bytes.fromhex("636166c383c2a9ff802b31")
assert WANT == b"caf\xc3\xa9\xff\x80+1"

uri_userinfo = b"postgres://r16u:caf\xc3\xa9%ff%80+1@127.0.0.1:56460/r16db"
uri_query = b"postgres://r16u@127.0.0.1:56460/r16db?password=caf\xc3\xa9%ff%80+1"

for label, uri_bytes in (("userinfo", uri_userinfo), ("query", uri_query)):
    raw_str = uri_bytes.decode("iso8859-15")
    parsed = pdu(raw_str)
    assert parsed is not None, label + " parse returned None"
    clean, pw = parsed
    assert pw == WANT, "%s pw=%s want=%s (buggy=%s)" % (
        label, pw.hex(), WANT.hex(), BUGGY.hex())
    assert pw != BUGGY, label + " produced the double-encoded bytes"
    assert b"\xc3\x83\xc2\xa9" not in pw, label + " contains c383c2a9"
    print("R16-LATIN1 ok %s pw=%s clean=%s" % (label, pw.hex(), clean))

comp = b"caf\xc3\xa9%ff%80+1".decode("iso8859-15")
direct = pg(comp)
assert direct == WANT, "direct pg=%s" % (direct is not None and direct.hex())
assert pg("%ff%80") == b"\xff\x80"
assert pg("a+b") == b"a+b"
assert pg("a\x00b") is None
print("R16-LATIN1 ok direct _pg_unquote_bytes + escape/+ /NUL contracts")
print("R16-LATIN1 ALL PASS fsenc=%s" % sys.getfilesystemencoding())
R16L1
r16_loc=""
for l in en_US.iso885915 en_US.iso88591 de_DE.iso88591 fr_FR.iso88591; do
  if locale -a 2>/dev/null | grep -Fqi "$l"; then r16_loc=$l; break; fi
done
if [ -n "$r16_loc" ]; then
  l1rc=0
  LC_ALL="$r16_loc" LANG="$r16_loc" python3 -I "$W/r16-latin1-check.py" "$W/r16-engine.py" \
    > "$W/r16-latin1.out" 2> "$W/r16-latin1.err" || l1rc=$?
  r16_eq 0 "$l1rc" "R16-2 Latin-1/ISO-8859 tooth under $r16_loc exits 0"
  if grep -q 'R16-LATIN1 ALL PASS' "$W/r16-latin1.out"; then
    r16_ok "R16-2 Latin-1 extracted engine ALL PASS ($(grep -o 'fsenc=[^ ]*' "$W/r16-latin1.out" | head -1))"
  else
    r16_bad "R16-2 Latin-1 tooth did not pass: out=$(cat "$W/r16-latin1.out" 2>/dev/null) err=$(cat "$W/r16-latin1.err" 2>/dev/null)"
  fi
else
  r16_bad "R16-2 no ISO-8859-1/15 locale available for the filesystem-encoding tooth"
fi

if [ "$r16_fail" -ne 0 ]; then
  echo "r16-selftest: FAILURES above ($r16_fail), assertions run=$r16_n"
  exit 1
fi
echo "r16-selftest: all $r16_n R16 teeth passed (R16-1 pre-stop address resolution ordering x7 children + trace/marker teeth; R16-2 literal UTF-8 byte matrix x2 forms x2 locales + ISO-8859 extracted engine)"
R16SELF
chmod +x "$r5_tmpd/r16-selftest.sh"
check "R16 behavioral: R16-1..R16-3 Mac24 Codex High CR R15 closure teeth (pre-stop address resolution in restart_legacy + restart_go_uds with state-aware mock systemctl and marker/trace assertions; literal c3a9 byte matrix x userinfo/query x ambient/C locales; genuine ISO-8859-15 extracted-engine tooth)" \
  bash "$r5_tmpd/r16-selftest.sh" "$r5_tmpd/r16-work" "$repo" "$r5_tmpd/r12-check-env-python.fn" "$r5_tmpd/r14-dbexec.fn"

# --- R16 outer static pins: P2-1 README reconciliation + Round 16 docs ------
check "R16-P2-1 README pin: the old 'mirror the Rust CLI strictness' and 'neither layer can be redirected' overclaims are gone" \
  bash -c 't=$(tr "\n" " " < "$1"); ! printf "%s" "$t" | grep -qF "mirror the Rust CLI strictness" && ! printf "%s" "$t" | grep -qF "neither layer can be redirected at a FIFO, symlink or oversized file"' _ "$r10_readme"
check "R16-P2-1 README pin: reconciled paragraph distinguishes shared grammar/owner modes from deploy-only single-FD/cap/.strip guards and the Rust two-step no-cap path" \
  bash -c '
    t=$(tr "\n" " " < "$1")
    for p in "SAME credential grammar" "os.O_RDONLY | os.O_NONBLOCK" "os.O_NOFOLLOW" "os.fstat(fd).st_mode" "1 MiB" "64 KiB" ".strip()" "symlink_metadata" "fs::read" "size cap of its own"; do
      printf "%s" "$t" | grep -qF "$p" || { echo "R16-P2-1 missing README token: $p" >&2; exit 1; }
    done
    n=$(grep -cF "crates/spawn-cli/src/config.rs:26-85" "$1"); [ "$n" -ge 4 ]
  ' _ "$r10_readme"
check "R16-P1-1 README pin: Round 16 note documents the shared predicate, positional addresses, relocated go reads and the not-found skip" \
  bash -c '
    t=$(tr "\n" " " < "$1")
    for p in "Round 16 (Mac24 Codex High CR R15 closure)" "phase2_rollback_needed()" "not-found inactive" "restart_legacy_rollback_units \"\$serve_addr\" \"\$gw_addr\" \"\$jev_addr\"" "R16-1..R16-3" "BEFORE"; do
      printf "%s" "$t" | grep -qF "$p" || { echo "R16-P1-1 missing README token: $p" >&2; exit 1; }
    done
  ' _ "$r10_readme"
check "R16-P1-2 README pin: Round 16 note documents os.fsencode recovery, the exact byte target and the locale matrix" \
  bash -c '
    t=$(tr "\n" " " < "$1")
    for p in "unquote_to_bytes(os.fsencode(raw))" "unquote_to_bytes(os.fsencode(k_raw))" "636166c3a9ff802b31" "LC_ALL=C PYTHONCOERCECLOCALE=0" "en_US.iso885915"; do
      printf "%s" "$t" | grep -qF "$p" || { echo "R16-P1-2 missing README token: $p" >&2; exit 1; }
    done
  ' _ "$r10_readme"
check "R16 test pin: the R16 embedded suite is generated and invoked from test-deploy.sh" \
  bash -c 'grep -qF "cat > \"\$r5_tmpd/r16-selftest.sh\" <<'"'"'R16SELF'"'"'" "$1" && grep -qF "bash \"\$r5_tmpd/r16-selftest.sh\"" "$1"' _ "${BASH_SOURCE[0]}"

# === R17: Mac24 Codex High CR R16 closure (P1 single-decision carry + P2 doc) ===
# The R17 suite runs the THREE REAL extracted function bodies (same extractor
# as the static pins) with every collaborator mocked, so the race/fail-closed
# teeth are hermetic and offline. The P2 wording is pinned by outer greps.
r5_func_body stop_phase2_units_if_active "$r5_tmpd/r17-stop.fn"
r5_func_body restart_legacy_rollback_units "$r5_tmpd/r17-rbu.fn"
r5_func_body restart_legacy "$r5_tmpd/r17-legacy.fn"
cat > "$r5_tmpd/r17-selftest.sh" <<'R17SELF'
#!/bin/bash
# R17 teeth — permanent closure of Mac24 Codex High CR R16 on e39194d51.
#   R17-1 UPDATED FOR R18 (the R17 carry/[preflight_needed] contract was
#         superseded by the R18 closure of the sole R17 High CR P1): the REAL
#         extracted stop_phase2_units_if_active now takes NO decision arg,
#         samples phase2_rollback_needed EXACTLY ONCE, writes the marker only
#         on a true sample, and ALWAYS issues the edge trio + core pair
#         grouped stops; a gw/out unit running after a false sample latches
#         phase2_stopped and writes the marker mid-loop. The REAL extracted
#         restart_legacy now resolves all three addresses UNCONDITIONALLY
#         (hence the unit_state mock below) and calls the bare stop. The full
#         R18-a..R18-d matrix (trace order, real-source fail-closed child)
#         lives in r18-selftest.sh; these R17-1 arms keep the extracted-body
#         contract teeth green in the R17 suite.
#   R17-2 P1 pre-resolved-empty fail-closed on the REAL extracted
#         restart_legacy_rollback_units: `"" "" ""` returns 1 before any
#         read/systemctl; `"127.0.0.1:8787" "" ""` with the gateway restart
#         rc 0 returns 1 at the empty gw WITHOUT calling read_unit_env_setting;
#         the 0-arg call still performs the three in-function reads and
#         reaches the readiness waits + path restarts (R15-2 path stays).
set -u
set +e
W=$1
STOPFN=$2
RBUFN=$3
LEGACYFN=$4
mkdir -p "$W"
r17_fail=0
r17_n=0
r17_ok() { r17_n=$((r17_n + 1)); printf 'r17-selftest ok %03d: %s\n' "$r17_n" "$1"; }
r17_bad() { r17_fail=$((r17_fail + 1)); printf 'r17-selftest FAIL: %s\n' "$1"; }
r17_eq() {
  if [ "$1" = "$2" ]; then r17_ok "$3"; else r17_bad "$3 (expected [$1] got [$2])"; fi
}
r17_trace_has() {
  if grep -qF "$1" "$R17_TRACE" 2>/dev/null; then r17_ok "$2"; else
    r17_bad "$2: trace=$(cat "$R17_TRACE" 2>/dev/null)"; fi
}
r17_trace_absent() {
  if ! grep -qF "$1" "$R17_TRACE" 2>/dev/null; then r17_ok "$2"; else
    r17_bad "$2: unexpected [$1] in trace: $(grep -F "$1" "$R17_TRACE" 2>/dev/null)"; fi
}
r17_trace_empty() {
  if [ ! -s "$R17_TRACE" ]; then r17_ok "$1"; else r17_bad "$1: trace=$(cat "$R17_TRACE" 2>/dev/null)"; fi
}
echo "r17-selftest: start bash=$BASH_VERSION"
# Load the THREE REAL extracted function bodies under test.
# shellcheck disable=SC1090
. "$STOPFN"
# shellcheck disable=SC1090
. "$RBUFN"
# shellcheck disable=SC1090
. "$LEGACYFN"

R17_TRACE=$W/trace
R17_MARKER=$W/live/phase2-rollback.pending
mkdir -p "$W/live"
live=$W/live
core_sock_timeout_secs=1
phase2_stopped=0

# ---- collaborator mocks -----------------------------------------------------
r17_prn_calls=0
r17_prn_mode=always-false   # always-false / always-true
phase2_rollback_needed() {
  r17_prn_calls=$((r17_prn_calls + 1))
  printf 'PRN_CALL %s\n' "$r17_prn_calls" >> "$R17_TRACE"
  case "$r17_prn_mode" in
    always-true) return 0 ;;
    *) return 1 ;;
  esac
}
phase2_rollback_marker() { printf '%s\n' "$R17_MARKER"; }
write_phase2_rollback_marker() {
  printf 'WRITE_MARKER\n' >> "$R17_TRACE"
  mkdir -p "$(dirname "$R17_MARKER")"
  : > "$R17_MARKER"
  return 0
}
stop_together() { printf 'STOP_TOGETHER %s\n' "$*" >> "$R17_TRACE"; return 0; }
# R18: restart_legacy samples unit_state for gw/jev unconditionally.
r17_us_calls=0
unit_state() {
  r17_us_calls=$((r17_us_calls + 1))
  printf 'UNIT_STATE %s\n' "$1" >> "$R17_TRACE"
  printf 'loaded inactive\n'
}
# Scriptable unit_running: all (old always-running mock), none, gw (only gw).
r17_ur_mode=all
unit_running() {
  printf 'UNIT_RUNNING %s\n' "$1" >> "$R17_TRACE"
  case "$r17_ur_mode" in
    none) return 1 ;;
    gw) [ "$1" = "spawn-node-gw.service" ] ;;
    *) return 0 ;;
  esac
}
say() { :; }
systemctl() { printf 'SYSTEMCTL %s\n' "$*" >> "$R17_TRACE"; return 0; }
wait_for_unit_http_ready() { printf 'WAIT_HTTP %s\n' "$*" >> "$R17_TRACE"; return 0; }
restart_if_installed() { printf 'RESTART_PATH %s\n' "$*" >> "$R17_TRACE"; return 0; }
r17_read_calls=0
read_unit_env_setting() {
  r17_read_calls=$((r17_read_calls + 1))
  printf 'READ_ENV %s\n' "$*" >> "$R17_TRACE"
  local out=${5-}
  case "$3" in
    SPAWN_SERVE_ADDRESS) [ -n "$out" ] && printf -v "$out" '%s' '127.0.0.1:8787' ;;
    SPAWN_NODE_GATEWAY_LISTEN) [ -n "$out" ] && printf -v "$out" '%s' '127.0.0.1:18096' ;;
    JEV_RELAY_ADDRESS) [ -n "$out" ] && printf -v "$out" '%s' '127.0.0.1:8790' ;;
  esac
  return 0
}

# === R17-1a (R18 contract): the real stop always groups + samples once =====
: > "$R17_TRACE"; r17_prn_calls=0; phase2_stopped=0; r17_ur_mode=none; rm -f "$R17_MARKER"
r17_rc=0
stop_phase2_units_if_active || r17_rc=$?
r17_eq 0 "$r17_rc" "R17-1a(R18) false-sample stop returns 0"
r17_eq 1 "$r17_prn_calls" "R17-1a(R18) the predicate is sampled EXACTLY ONCE by the stop"
r17_eq 0 "$phase2_stopped" "R17-1a(R18) false sample with no running gw/out leaves phase2_stopped=0"
r17_trace_has "STOP_TOGETHER spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service" \
  "R17-1a(R18) the edge path/socket/service trio is ALWAYS grouped even on a false sample"
r17_trace_has "STOP_TOGETHER spawn-core.socket spawn-core.service" \
  "R17-1a(R18) the core socket/service pair is ALWAYS grouped even on a false sample"
r17_trace_absent "WRITE_MARKER" "R17-1a(R18) false sample + no running gw/out writes zero marker"
r17_trace_absent "SYSTEMCTL --user stop" "R17-1a(R18) no gw/out unit is running -> zero single-unit stops"
r17_eq 1 "$( [ ! -e "$R17_MARKER" ] && echo 1 || echo 0 )" "R17-1a(R18) no rollback marker file"

: > "$R17_TRACE"; r17_prn_calls=0; phase2_stopped=0; r17_ur_mode=all; rm -f "$R17_MARKER"
r17_rc=0
stop_phase2_units_if_active || r17_rc=$?
r17_eq 0 "$r17_rc" "R17-1a(R18) true-sample stop returns 0"
r17_eq 1 "$r17_prn_calls" "R17-1a(R18) true-sample stop still samples exactly once"
r17_eq 1 "$phase2_stopped" "R17-1a(R18) true sample sets phase2_stopped=1"
r17_eq 1 "$(grep -c '^WRITE_MARKER$' "$R17_TRACE")" "R17-1a(R18) the marker is written exactly once (top branch; loop latch does not re-write)"
r17_trace_has "STOP_TOGETHER spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service" \
  "R17-1a(R18) true-sample edge trio grouped stop"
r17_trace_has "SYSTEMCTL --user stop spawn-node-gw.service" "R17-1a(R18) running gw unit is stopped"
r17_trace_has "SYSTEMCTL --user stop spawn-node-out.service" "R17-1a(R18) running out unit is stopped"
r17_trace_has "STOP_TOGETHER spawn-core.socket spawn-core.service" "R17-1a(R18) true-sample core pair grouped stop"

: > "$R17_TRACE"; r17_prn_calls=0; phase2_stopped=0; r17_ur_mode=gw; rm -f "$R17_MARKER"
r17_rc=0
stop_phase2_units_if_active || r17_rc=$?
r17_eq 0 "$r17_rc" "R17-1a(R18) false sample + mid-loop running gw returns 0"
r17_eq 1 "$phase2_stopped" "R17-1a(R18) the mid-loop gw latch flips phase2_stopped to 1"
r17_eq 1 "$(grep -c '^WRITE_MARKER$' "$R17_TRACE")" "R17-1a(R18) the mid-loop latch writes the marker exactly once"
r17_trace_has "SYSTEMCTL --user stop spawn-node-gw.service" "R17-1a(R18) the racing gw is stopped after the latch"
r17_trace_absent "SYSTEMCTL --user stop spawn-node-out.service" "R17-1a(R18) out is not running in the gw-only mode"
r17_eq 1 "$( [ -e "$R17_MARKER" ] && echo 1 || echo 0 )" "R17-1a(R18) the latched marker file exists"
r17_ur_mode=all

# === R17-1b (R18 contract): restart_legacy unconditional pre-resolve =========
: > "$R17_TRACE"; r17_prn_calls=0; r17_read_calls=0; r17_us_calls=0; phase2_stopped=0
r17_prn_mode=always-false; r17_ur_mode=none; rm -f "$R17_MARKER"
r17_rc=0
restart_legacy || r17_rc=$?
r17_eq 0 "$r17_rc" "R17-1b(R18) restart_legacy with predicate FALSE completes rc0"
r17_eq 3 "$r17_read_calls" "R17-1b(R18) all THREE addresses are resolved UNCONDITIONALLY before the stop"
# unit_state is called inside $(...) command substitutions in restart_legacy, so
# a mock-side counter would mutate a subshell copy; count the persisted trace.
r17_eq 2 "$(grep -c '^UNIT_STATE ' "$R17_TRACE")" "R17-1b(R18) gw/jev unit_state sampled unconditionally (two trace lines)"
r17_eq 1 "$r17_prn_calls" "R17-1b(R18) the predicate is sampled exactly once, inside the stop"
r17_eq 0 "$phase2_stopped" "R17-1b(R18) false sample + no running units leaves phase2_stopped=0"
r17_trace_has "READ_ENV spawn-serve.service $W/live/spawn.env SPAWN_SERVE_ADDRESS 127.0.0.1:8787 serve_addr" \
  "R17-1b(R18) the serve read carries the live spawn.env fallback"
r17_trace_has "UNIT_STATE spawn-node-gateway.service" "R17-1b(R18) gateway state sampled before its read"
r17_trace_has "UNIT_STATE spawn-jev-relay.service" "R17-1b(R18) jev state sampled before its read"
r17_trace_has "STOP_TOGETHER spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service" \
  "R17-1b(R18) the edge trio grouped stop still runs on the false path"
r17_trace_has "STOP_TOGETHER spawn-core.socket spawn-core.service" \
  "R17-1b(R18) the core pair grouped stop still runs on the false path"
r17_trace_absent "WRITE_MARKER" "R17-1b(R18) no marker on the false/no-running path"
r17_trace_absent "SYSTEMCTL --user stop" "R17-1b(R18) zero single-unit stops on the all-absent false path"
r17_trace_has "SYSTEMCTL --user restart spawn-loop spawn-integrate spawn-serve" \
  "R17-1b(R18) the legacy loop/integrate/serve trio is restarted"
r17_trace_absent "WAIT_HTTP" "R17-1b(R18) RBU is not called when phase2_stopped=0 (no readiness waits)"
r17_trace_absent "RESTART_PATH" "R17-1b(R18) the optional path watchers are not restarted on the false path"
r17_ur_mode=all
r17_prn_mode=always-false

# === R17-2: pre-resolved-empty fail-closed + 0-arg read preservation ========
: > "$R17_TRACE"; r17_read_calls=0
r17_rc=0
restart_legacy_rollback_units "" "" "" || r17_rc=$?
r17_eq 1 "$r17_rc" "R17-2 empty-all pre-resolved call returns 1 fail-closed"
r17_eq 0 "$r17_read_calls" "R17-2 empty-all calls read_unit_env_setting ZERO times"
r17_trace_absent "SYSTEMCTL" "R17-2 empty-all returns before any systemctl restart"
r17_trace_absent "WAIT_HTTP" "R17-2 empty-all returns before any readiness wait"

: > "$R17_TRACE"; r17_read_calls=0
r17_rc=0
restart_legacy_rollback_units "127.0.0.1:8787" "" "" || r17_rc=$?
r17_eq 1 "$r17_rc" "R17-2 serve-only with empty gw/jev returns 1 when gw restart is rc0"
r17_eq 0 "$r17_read_calls" "R17-2 pre-resolved empty gw never triggers a late read_unit_env_setting"
r17_trace_has "WAIT_HTTP spawn-serve.service 127.0.0.1:8787 / 1" \
  "R17-2 the pre-resolved serve address is used for its readiness wait"
r17_trace_has "SYSTEMCTL --user restart spawn-node-gateway.service" \
  "R17-2 the gateway is restarted and its rc=0 branch is entered"
r17_trace_absent "WAIT_HTTP spawn-node-gateway.service" \
  "R17-2 the empty pre-resolved gw fails before the gateway readiness wait"
r17_trace_absent "SYSTEMCTL --user restart spawn-jev-relay.service" \
  "R17-2 the empty gw aborts before the jev restart"

: > "$R17_TRACE"; r17_read_calls=0
r17_rc=0
restart_legacy_rollback_units || r17_rc=$?
r17_eq 0 "$r17_rc" "R17-2 zero-arg call (R15-2 path) still completes rc0"
r17_eq 3 "$r17_read_calls" "R17-2 zero-arg call performs the three in-function reads (serve/gw/jev)"
r17_eq 3 "$(grep -c '^READ_ENV' "$R17_TRACE")" "R17-2 trace records exactly three READ_ENV calls"
r17_trace_has "WAIT_HTTP spawn-node-gateway.service 127.0.0.1:18096 / 1" \
  "R17-2 zero-arg gw wait uses the in-function-resolved address"
r17_trace_has "WAIT_HTTP spawn-jev-relay.service 127.0.0.1:8790 /healthz 1 200" \
  "R17-2 zero-arg jev wait uses the in-function-resolved address and /healthz 200"
r17_trace_has "RESTART_PATH spawn-node-gateway.path" "R17-2 zero-arg reaches the gateway path watcher restart"
r17_trace_has "RESTART_PATH spawn-jev-relay.path" "R17-2 zero-arg reaches the jev path watcher restart"

if [ "$r17_fail" -ne 0 ]; then
  echo "r17-selftest: FAILURES above ($r17_fail), assertions run=$r17_n"
  exit 1
fi
echo "r17-selftest: all $r17_n R17 teeth passed (R17-1 rewritten to the R18 final contract: unconditional 3-address pre-resolve + one predicate sample + always grouped edge/core stops + mid-loop gw latch; R17-2 pre-resolved-empty fail-closed + 0-arg in-function reads unchanged)"
R17SELF
chmod +x "$r5_tmpd/r17-selftest.sh"
check "R17 behavioral (R18-updated R17-1 + unchanged R17-2): REAL extracted stop/restart_legacy/rbu bodies — R17-1 now asserts the R18 contract (false/true/mid-loop stop arms with scriptable unit_running + unit_state mock; restart_legacy resolves 3 addrs unconditionally, samples once inside stop, always groups, no marker/RBU on the false path); R17-2 keeps the pre-resolved empty-all/serve-only fail-closed zero-read teeth and the 0-arg three-read path" \
  bash "$r5_tmpd/r17-selftest.sh" "$r5_tmpd/r17-work" "$r5_tmpd/r17-stop.fn" "$r5_tmpd/r17-rbu.fn" "$r5_tmpd/r17-legacy.fn"

# --- R17 outer static pins: P2-1 Rust parity accuracy + P2-2 locale accuracy
check "R17-P2-1 README pin: the inaccurate 'Rust would open/read a FIFO after metadata' claim is removed" \
  bash -c '! grep -qF "even though the Rust two-step path would open and read such a file after its metadata step" "$1"' _ "$r10_readme"
check "R17-P2-1 README pin: accurate Rust symlink_metadata rejection of symlink/non-regular FIFO + replacement window + cap differences" \
  bash -c '
    t=$(tr "\n" " " < "$1" | tr -s " ")
    for p in "ALSO rejects a symlink or non-regular file (including a FIFO)" "fs::symlink_metadata" "must be a regular file" "replacement window" "os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW" "os.fstat(fd)" "64 KiB cap" "1 MiB cap" ".strip()"; do
      printf "%s" "$t" | grep -qF "$p" || { echo "R17-P2-1 missing README token: $p" >&2; exit 1; }
    done
  ' _ "$r10_readme"
check "R17-P2-2 deploy.sh pin: _pg_unquote_bytes docstring separates Latin-1 double-encode from LC_ALL=C UTF-8-mode/ASCII-surrogateescape" \
  bash -c '
    f="$1"
    grep -qF "Latin-1 / ISO-8859-1 / ISO-8859-15 filesystem encoding" "$f" || exit 1
    grep -qF "U+00C3 U+00A9" "$f" || exit 1
    grep -qF "c3 83 c2 a9" "$f" || exit 1
    grep -qF "UTF-8 mode" "$f" || exit 1
    grep -qF "surrogateescape" "$f" || exit 1
    grep -qF "os.fsencode" "$f" || exit 1
    ! grep -qF "Under a non-UTF-8 locale (e.g." "$f" || exit 1
  ' _ "$r10_deploy"
check "R17-P2-2 README pin: the C-locale vs Latin-1 conflation is replaced by the three-case fsencode recovery explanation" \
  bash -c '
    f="$1"
    ! grep -qF "ISO-8859-1 is reversed" "$f" || exit 1
    t=$(tr "\n" " " < "$f" | tr -s " ")
    for p in "Latin-1 / ISO-8859-1 / ISO-8859-15" "U+00C3 U+00A9" "c3 83 c2 a9" "UTF-8 mode" "ASCII codec with" "surrogateescape" "recovers the exact original POSIX bytes"; do
      printf "%s" "$t" | grep -qF "$p" || { echo "R17-P2-2 missing README token: $p" >&2; exit 1; }
    done
  ' _ "$r10_readme"
check "R17 README pin: Round 17 banner maps the R17-1 race-carry and R17-2 empty-pre-resolved teeth and names pre_resolved" \
  bash -c '
    t=$(tr "\n" " " < "$1" | tr -s " ")
    for p in "Round 17 (Mac24 Codex High CR R16 closure)" "R17-1..R17-2" "R17-1 tooth" "R17-2 tooth" "pre_resolved" "rollback_needed"; do
      printf "%s" "$t" | grep -qF "$p" || { echo "R17 README missing token: $p" >&2; exit 1; }
    done
  ' _ "$r10_readme"
check "R17 test pin: the R17 embedded suite is generated and invoked from test-deploy.sh" \
  bash -c 'grep -qF "cat > \"\$r5_tmpd/r17-selftest.sh\" <<'"'"'R17SELF'"'"'" "$1" && grep -qF "bash \"\$r5_tmpd/r17-selftest.sh\"" "$1"' _ "${BASH_SOURCE[0]}"

# === R18: Mac24 Codex High CR R17 closure (sole P1: unconditional pre-resolve
# + always-grouped edge/core stops + mid-stop latch) ==========================
# The R18 suite runs the THREE REAL extracted function bodies with every
# collaborator mocked for deterministic trace-order teeth (R18-a/b/d), plus a
# nested child that sources the REAL deploy/deploy.sh with real chmod-000 and
# mkfifo EnvironmentFiles and an all-absent mock systemctl (R18-c), proving
# the fail-closed ordering end to end with no PG/cargo/network.
r5_func_body stop_phase2_units_if_active "$r5_tmpd/r18-stop.fn"
r5_func_body restart_legacy_rollback_units "$r5_tmpd/r18-rbu.fn"
r5_func_body restart_legacy "$r5_tmpd/r18-legacy.fn"
cat > "$r5_tmpd/r18-selftest.sh" <<'R18SELF'
#!/bin/bash
# R18 teeth — permanent closure of the SOLE remaining P1 from Mac24 Codex
# High CR R17 on e6cfeea2 (the R17 carry/[preflight_needed] contract left a
# hole: a FALSE preflight skipped address pre-resolution and the carried-0
# early return skipped the grouped edge/core stops, so a Phase 2 activation
# racing the legacy restart could keep 127.0.0.1:8787).
#   R18-a predicate-FALSE path on the REAL extracted restart_legacy: all three
#         addresses are resolved FIRST (3 reads), the predicate is sampled
#         exactly once inside the bare stop, the exact edge-trio and core-pair
#         grouped stops ALWAYS run, zero marker, zero single-unit stops, the
#         legacy trio restarts and RBU is never called.
#   R18-b false sample + mid-stop gw activation: the gw loop latch flips
#         phase2_stopped, writes the marker once and stops gw; restart_legacy
#         then drives the REAL extracted RBU with the three pre-resolved
#         addresses (exact wait vectors) and ZERO late reads (read mock count
#         stays 3; every READ_ENV precedes the first WAIT_HTTP); the marker
#         is cleared after the successful rollback units.
#   R18-c nested child sources the REAL deploy/deploy.sh with real
#         chmod-000 / mkfifo EnvironmentFiles and a state-aware mock
#         systemctl under a NO-marker, all-Phase2-absent world: serve/gw/jev
#         unreadable arms and a FIFO serve arm all exit rc1 with the exact
#         reader diagnostic and ZERO stops/restarts/marker; an all-good
#         all-absent child exits rc0 with the legacy trio restarted and zero
#         stop calls (the real stop_together filters every absent unit).
#   R18-d the unchanged R17-2 latch cases on the REAL extracted RBU:
#         "" "" "" and serve-only empty gw fail closed with zero reads; the
#         0-arg call performs exactly the three in-function reads.
set -u
set +e
W=${1:?usage: r18-selftest.sh <work> <repo> <stop.fn> <rbu.fn> <legacy.fn>}
REPO=${2:?}
STOPFN=$3
RBUFN=$4
LEGACYFN=$5
mkdir -p "$W"
r18_fail=0
r18_n=0
r18_ok() { r18_n=$((r18_n + 1)); printf 'r18-selftest ok %03d: %s\n' "$r18_n" "$1"; }
r18_bad() { r18_fail=$((r18_fail + 1)); printf 'r18-selftest FAIL: %s\n' "$1"; }
r18_eq() {
  if [ "$1" = "$2" ]; then r18_ok "$3"; else r18_bad "$3 (expected [$1] got [$2])"; fi
}
r18_trace_has() {
  if grep -qF "$1" "$R18_TRACE" 2>/dev/null; then r18_ok "$2"; else
    r18_bad "$2: trace=$(cat "$R18_TRACE" 2>/dev/null)"; fi
}
r18_trace_absent() {
  if ! grep -qF "$1" "$R18_TRACE" 2>/dev/null; then r18_ok "$2"; else
    r18_bad "$2: unexpected [$1] in trace: $(grep -F "$1" "$R18_TRACE" 2>/dev/null)"; fi
}
# r18_order <label> <trace> <patternA> <patternB> ...: first-match line numbers
# must be strictly increasing in the given order.
r18_order() {
  local label=$1 tf=$2; shift 2
  local prev=0 pat ln
  for pat in "$@"; do
    ln=$(grep -nF "$pat" "$tf" 2>/dev/null | head -1 | cut -d: -f1)
    if [ -z "$ln" ]; then r18_bad "$label: missing trace pattern [$pat]"; return; fi
    if [ "$ln" -le "$prev" ]; then
      r18_bad "$label: order broken at [$pat] line $ln (previous boundary $prev)"
      return
    fi
    prev=$ln
  done
  r18_ok "$label"
}
echo "r18-selftest: start bash=$BASH_VERSION repo=$REPO"
# Load the THREE REAL extracted function bodies under test.
# shellcheck disable=SC1090
. "$STOPFN"
# shellcheck disable=SC1090
. "$RBUFN"
# shellcheck disable=SC1090
. "$LEGACYFN"

R18_TRACE=$W/trace
R18_MARKER=$W/live/phase2-rollback.pending
mkdir -p "$W/live"
live=$W/live
core_sock_timeout_secs=1
phase2_stopped=0

# ---- collaborator mocks: every call is traced, modes are scriptable -------
r18_prn_calls=0
r18_prn_mode=false
phase2_rollback_needed() {
  r18_prn_calls=$((r18_prn_calls + 1))
  printf 'PRN_CALL %s\n' "$r18_prn_calls" >> "$R18_TRACE"
  case "$r18_prn_mode" in true) return 0 ;; *) return 1 ;; esac
}
phase2_rollback_marker() { printf '%s\n' "$R18_MARKER"; }
write_phase2_rollback_marker() {
  printf 'WRITE_MARKER\n' >> "$R18_TRACE"
  mkdir -p "$(dirname "$R18_MARKER")"
  : > "$R18_MARKER"
  return 0
}
stop_together() { printf 'STOP_TOGETHER %s\n' "$*" >> "$R18_TRACE"; return 0; }
r18_us_mode=loaded-inactive
unit_state() {
  printf 'UNIT_STATE %s\n' "$1" >> "$R18_TRACE"
  case "$r18_us_mode" in
    not-found) printf 'not-found inactive\n' ;;
    *) printf 'loaded inactive\n' ;;
  esac
}
r18_ur_mode=none
unit_running() {
  printf 'UNIT_RUNNING %s\n' "$1" >> "$R18_TRACE"
  case "$r18_ur_mode" in
    none) return 1 ;;
    gw) [ "$1" = "spawn-node-gw.service" ] ;;
    all) return 0 ;;
    *) return 1 ;;
  esac
}
say() { :; }
systemctl() { printf 'SYSTEMCTL %s\n' "$*" >> "$R18_TRACE"; return 0; }
wait_for_unit_http_ready() { printf 'WAIT_HTTP %s\n' "$*" >> "$R18_TRACE"; return 0; }
restart_if_installed() { printf 'RESTART_PATH %s\n' "$*" >> "$R18_TRACE"; return 0; }
r18_read_calls=0
read_unit_env_setting() {
  r18_read_calls=$((r18_read_calls + 1))
  printf 'READ_ENV %s\n' "$*" >> "$R18_TRACE"
  local out=${5-}
  case "$3" in
    SPAWN_SERVE_ADDRESS) [ -n "$out" ] && printf -v "$out" '%s' '127.0.0.1:8787' ;;
    SPAWN_NODE_GATEWAY_LISTEN) [ -n "$out" ] && printf -v "$out" '%s' '127.0.0.1:18096' ;;
    JEV_RELAY_ADDRESS) [ -n "$out" ] && printf -v "$out" '%s' '127.0.0.1:8790' ;;
  esac
  return 0
}

# === R18-a: predicate FALSE, nothing running -> unconditional reads + groups
: > "$R18_TRACE"; r18_prn_calls=0; r18_read_calls=0; phase2_stopped=0
r18_prn_mode=false; r18_ur_mode=none; r18_us_mode=loaded-inactive; rm -f "$R18_MARKER"
r18_rc=0
restart_legacy || r18_rc=$?
r18_eq 0 "$r18_rc" "R18-a false-path restart_legacy completes rc0"
r18_eq 3 "$r18_read_calls" "R18-a all three addresses resolved unconditionally (3 read calls)"
r18_eq 3 "$(grep -c '^READ_ENV' "$R18_TRACE")" "R18-a trace records exactly three READ_ENV lines"
r18_eq 1 "$r18_prn_calls" "R18-a predicate sampled exactly once (inside the stop)"
r18_eq 0 "$phase2_stopped" "R18-a phase2_stopped stays 0 on the false/no-running path"
r18_eq 1 "$( [ ! -e "$R18_MARKER" ] && echo 1 || echo 0 )" "R18-a zero rollback marker file"
r18_trace_has "SPAWN_SERVE_ADDRESS 127.0.0.1:8787 serve_addr" "R18-a serve address resolved"
r18_trace_has "SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr" "R18-a gateway address resolved even though the predicate is false"
r18_trace_has "JEV_RELAY_ADDRESS 127.0.0.1:8790 jev_addr" "R18-a jev address resolved even though the predicate is false"
r18_trace_has "STOP_TOGETHER spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service" \
  "R18-a the exact edge path/socket/service trio grouped stop is issued"
r18_trace_has "STOP_TOGETHER spawn-core.socket spawn-core.service" \
  "R18-a the exact core socket/service pair grouped stop is issued"
r18_trace_absent "WRITE_MARKER" "R18-a the marker write is never reached"
r18_trace_absent "SYSTEMCTL --user stop" "R18-a no gw/out unit running -> zero single-unit stop calls"
r18_trace_has "SYSTEMCTL --user restart spawn-loop spawn-integrate spawn-serve" \
  "R18-a the legacy trio is restarted after the stop sequence"
r18_trace_absent "WAIT_HTTP" "R18-a RBU is not called (no readiness waits) when phase2_stopped=0"
r18_trace_absent "RESTART_PATH" "R18-a the optional path watchers are not restarted on the false path"
r18_order "R18-a strict order: 3 reads -> single predicate sample -> edge trio -> core pair -> legacy trio restart" \
  "$R18_TRACE" \
  "READ_ENV spawn-serve.service" \
  "SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr" \
  "JEV_RELAY_ADDRESS 127.0.0.1:8790 jev_addr" \
  "PRN_CALL 1" \
  "STOP_TOGETHER spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service" \
  "STOP_TOGETHER spawn-core.socket spawn-core.service" \
  "SYSTEMCTL --user restart spawn-loop spawn-integrate spawn-serve"

# === R18-b: false sample + mid-stop gw activation -> latch + positional RBU
: > "$R18_TRACE"; r18_prn_calls=0; r18_read_calls=0; phase2_stopped=0
r18_prn_mode=false; r18_ur_mode=gw; r18_us_mode=loaded-inactive; rm -f "$R18_MARKER"
r18_rc=0
restart_legacy || r18_rc=$?
r18_eq 0 "$r18_rc" "R18-b mid-stop activation path completes rc0 (RBU waits all serve)"
r18_eq 3 "$r18_read_calls" "R18-b exactly the three up-front reads; RBU performs ZERO late reads"
r18_eq 3 "$(grep -c '^READ_ENV' "$R18_TRACE")" "R18-b trace has exactly three READ_ENV lines total"
r18_eq 1 "$r18_prn_calls" "R18-b predicate still sampled exactly once"
r18_eq 1 "$phase2_stopped" "R18-b the mid-loop gw latch sets phase2_stopped=1"
r18_eq 1 "$(grep -c '^WRITE_MARKER$' "$R18_TRACE")" "R18-b the marker is written exactly once (mid-loop latch)"
r18_eq 1 "$( [ ! -e "$R18_MARKER" ] && echo 1 || echo 0 )" "R18-b the marker is cleared after the successful RBU chain"
r18_trace_has "SYSTEMCTL --user stop spawn-node-gw.service" "R18-b the racing gw is stopped after the latch"
r18_trace_absent "SYSTEMCTL --user stop spawn-node-out.service" "R18-b out is not running in the gw-only mode"
r18_trace_has "WAIT_HTTP spawn-serve.service 127.0.0.1:8787 / 1" \
  "R18-b RBU receives the pre-resolved serve address"
r18_trace_has "SYSTEMCTL --user restart spawn-node-gateway.service" \
  "R18-b RBU restarts the legacy gateway (rc0 branch)"
r18_trace_has "WAIT_HTTP spawn-node-gateway.service 127.0.0.1:18096 / 1" \
  "R18-b RBU receives the pre-resolved gateway address (no late re-read)"
r18_trace_has "WAIT_HTTP spawn-jev-relay.service 127.0.0.1:8790 /healthz 1 200" \
  "R18-b RBU receives the pre-resolved jev address and probes /healthz 200"
r18_trace_has "RESTART_PATH spawn-node-gateway.path" "R18-b the gateway path watcher is restarted"
r18_trace_has "RESTART_PATH spawn-jev-relay.path" "R18-b the jev path watcher is restarted"
r18_order "R18-b strict order: reads -> false sample -> edge group -> gw running -> latch marker -> gw stop -> core group -> trio -> RBU waits/paths" \
  "$R18_TRACE" \
  "READ_ENV spawn-serve.service" \
  "SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr" \
  "JEV_RELAY_ADDRESS 127.0.0.1:8790 jev_addr" \
  "PRN_CALL 1" \
  "STOP_TOGETHER spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service" \
  "UNIT_RUNNING spawn-node-gw.service" \
  "WRITE_MARKER" \
  "SYSTEMCTL --user stop spawn-node-gw.service" \
  "STOP_TOGETHER spawn-core.socket spawn-core.service" \
  "SYSTEMCTL --user restart spawn-loop spawn-integrate spawn-serve" \
  "WAIT_HTTP spawn-serve.service 127.0.0.1:8787 / 1" \
  "WAIT_HTTP spawn-node-gateway.service 127.0.0.1:18096 / 1" \
  "WAIT_HTTP spawn-jev-relay.service 127.0.0.1:8790 /healthz 1 200" \
  "RESTART_PATH spawn-node-gateway.path" \
  "RESTART_PATH spawn-jev-relay.path"
# Every READ_ENV must precede every WAIT_HTTP (no late reads after the stops).
r18_last_read=$(grep -n '^READ_ENV' "$R18_TRACE" | tail -1 | cut -d: -f1)
r18_first_wait=$(grep -n '^WAIT_HTTP' "$R18_TRACE" | head -1 | cut -d: -f1)
if [ -n "$r18_last_read" ] && [ -n "$r18_first_wait" ] && [ "$r18_last_read" -lt "$r18_first_wait" ]; then
  r18_ok "R18-b all three reads happen before the first RBU readiness wait (zero late reads)"
else
  r18_bad "R18-b a late read slipped after RBU: last_read=$r18_last_read first_wait=$r18_first_wait"
fi

# === R18-c: REAL deploy.sh source child with real bad files ================
RC=$W/r18c
mkdir -p "$RC"
printf 'SPAWN_SERVE_ADDRESS=127.0.0.1:8821\n' > "$RC/good-serve.env"; chmod 600 "$RC/good-serve.env"
printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:8822\n' > "$RC/good-gw.env"; chmod 600 "$RC/good-gw.env"
printf 'JEV_RELAY_ADDRESS=127.0.0.1:8823\n' > "$RC/good-jev.env"; chmod 600 "$RC/good-jev.env"
printf 'SPAWN_SERVE_ADDRESS=127.0.0.1:9921\n' > "$RC/unread-serve.env"; chmod 000 "$RC/unread-serve.env"
printf 'SPAWN_NODE_GATEWAY_LISTEN=127.0.0.1:9922\n' > "$RC/unread-gw.env"; chmod 000 "$RC/unread-gw.env"
printf 'JEV_RELAY_ADDRESS=127.0.0.1:9923\n' > "$RC/unread-jev.env"; chmod 000 "$RC/unread-jev.env"
mkfifo "$RC/fifo-serve.env"
r18c_mkunit() { # <scen> <unit-name> <env-file>
  mkdir -p "$RC/units-$1"
  printf '[Service]\nEnvironmentFile=%s\n' "$3" > "$RC/units-$1/$2"
}
# c1: the FIRST unconditional read (serve) is an unreadable chmod-000 file;
# gw/jev units do not exist -> their not-found skips are exercised for real.
r18c_mkunit c1-serve spawn-serve.service "$RC/unread-serve.env"
# c2: serve good; gateway installed+active with an unreadable EnvironmentFile.
r18c_mkunit c2-gw spawn-serve.service "$RC/good-serve.env"
r18c_mkunit c2-gw spawn-node-gateway.service "$RC/unread-gw.env"
mkdir -p "$RC/state-c2-gw"
printf 'loaded\n' > "$RC/state-c2-gw/spawn-node-gateway.service.load"
printf 'active\n' > "$RC/state-c2-gw/spawn-node-gateway.service.active"
# c3: serve good; gateway absent (not-found skip); jev installed+active bad.
r18c_mkunit c3-jev spawn-serve.service "$RC/good-serve.env"
r18c_mkunit c3-jev spawn-node-gateway.service "$RC/good-gw.env"
r18c_mkunit c3-jev spawn-jev-relay.service "$RC/unread-jev.env"
mkdir -p "$RC/state-c3-jev"
printf 'loaded\n' > "$RC/state-c3-jev/spawn-jev-relay.service.load"
printf 'active\n' > "$RC/state-c3-jev/spawn-jev-relay.service.active"
# c4: the serve EnvironmentFile is a real FIFO with no writer (S_ISREG guard).
r18c_mkunit c4-fifo spawn-serve.service "$RC/fifo-serve.env"
# c5: all three units installed with good env files; every Phase 2 unit absent.
r18c_mkunit c5-ok spawn-serve.service "$RC/good-serve.env"
r18c_mkunit c5-ok spawn-node-gateway.service "$RC/good-gw.env"
r18c_mkunit c5-ok spawn-jev-relay.service "$RC/good-jev.env"
cat > "$W/r18-realchild.sh" <<'R18REALCHILD'
#!/bin/bash
# R18-c one scenario: sources the REAL deploy/deploy.sh and calls the REAL
# restart_legacy with a state-aware mock systemctl. No marker is planted;
# absent state files answer not-found/inactive exactly like a host with no
# Phase 2 installed. Bad EnvironmentFiles are real chmod-000 files or a FIFO.
set -u
set +e
REPO=$1; RC=$2; SCEN=$3
cd "$REPO" || exit 98
export SPAWN_UNIT_DIR="$RC/units-$SCEN"
export HOME="$RC/home" XDG_CONFIG_HOME="$RC/home/.config"
export SPAWN_LIVE="$RC/live"
mkdir -p "$SPAWN_UNIT_DIR" "$HOME" "$SPAWN_LIVE"
TRACE="$RC/trace-$SCEN"
: > "$TRACE"
# shellcheck disable=SC1090
. "$REPO/deploy/deploy.sh" >/dev/null 2>&1 || { echo "R18C_SOURCE_FAIL"; exit 99; }
set +e -u
core_sock_timeout_secs=1
R18C_STATE="$RC/state-$SCEN"
systemctl() {
  printf 'systemctl %s\n' "$*" >> "$TRACE"
  local sub="" prop="" unit="" a
  for a in "$@"; do
    case "$a" in
      --user) ;;
      show|restart|stop) [ -z "$sub" ] && sub=$a ;;
      --property=*) prop=${a#--property=} ;;
      --value) ;;
      *) unit=$a ;;
    esac
  done
  case "$sub" in
    show)
      if [ "$prop" = LoadState ]; then
        if [ -f "$R18C_STATE/$unit.load" ]; then cat "$R18C_STATE/$unit.load"; else printf 'not-found\n'; fi
      else
        if [ -f "$R18C_STATE/$unit.active" ]; then cat "$R18C_STATE/$unit.active"; else printf 'inactive\n'; fi
      fi
      return 0 ;;
    restart) return 0 ;;
    stop) return 0 ;;
    *) return 0 ;;
  esac
}
wait_for_unit_http_ready() { printf 'wait-http %s\n' "$*" >> "$TRACE"; return 0; }
restart_if_installed() { printf 'restart-if-installed %s\n' "$*" >> "$TRACE"; return 0; }
say() { :; }
rc=0
restart_legacy || rc=$?
printf 'R18C_RC=%s\n' "$rc"
exit "$rc"
R18REALCHILD
chmod +x "$W/r18-realchild.sh"
r18c_run() { # <scen> <want-rc> <diag-key|-> <diag-file|->
  local scen=$1 want=$2 key=$3 file=$4 src
  timeout 30 bash "$W/r18-realchild.sh" "$REPO" "$RC" "$scen" \
    > "$RC/$scen.out" 2> "$RC/$scen.err"
  src=$?
  r18_eq "$want" "$src" "R18-c $scen child exit code $want"
  r18_eq "R18C_RC=$want" "$(grep '^R18C_RC=' "$RC/$scen.out" | head -1)" \
    "R18-c $scen reports R18C_RC=$want"
  if grep -q 'unbound variable' "$RC/$scen.err"; then
    r18_bad "R18-c $scen nounset abort: $(cat "$RC/$scen.err")"
  else
    r18_ok "R18-c $scen no nounset abort under set +e -u"
  fi
  if [ "$key" != "-" ]; then
    if grep -qF "deploy: precheck failed: cannot read $key from $file (reader exit 1)" "$RC/$scen.err"; then
      r18_ok "R18-c $scen exact fail-closed diagnostic (reader exit 1)"
    else
      r18_bad "R18-c $scen missing exact diagnostic for $key from $file; stderr=$(cat "$RC/$scen.err" 2>/dev/null)"
    fi
  fi
  if grep -qF "systemctl --user stop" "$RC/trace-$scen" 2>/dev/null; then
    r18_bad "R18-c $scen a stop ran before the failed read: $(grep -F 'systemctl --user stop' "$RC/trace-$scen")"
  else
    r18_ok "R18-c $scen ZERO systemctl stop calls before the abort"
  fi
  if [ "$want" != "0" ]; then
    if grep -qF "systemctl --user restart spawn-loop" "$RC/trace-$scen" 2>/dev/null; then
      r18_bad "R18-c $scen legacy trio restarted despite the bad read"
    else
      r18_ok "R18-c $scen legacy trio never restarted"
    fi
  fi
  if [ -e "$RC/live/phase2-rollback.pending" ]; then
    r18_bad "R18-c $scen rollback marker written before the abort"
  else
    r18_ok "R18-c $scen no rollback marker"
  fi
}
r18c_run c1-serve 1 SPAWN_SERVE_ADDRESS "$RC/unread-serve.env"
r18c_run c2-gw 1 SPAWN_NODE_GATEWAY_LISTEN "$RC/unread-gw.env"
r18c_run c3-jev 1 JEV_RELAY_ADDRESS "$RC/unread-jev.env"
r18c_run c4-fifo 1 SPAWN_SERVE_ADDRESS "$RC/fifo-serve.env"
r18c_run c5-ok 0 - -
if grep -qF "systemctl --user restart spawn-loop spawn-integrate spawn-serve" "$RC/trace-c5-ok" 2>/dev/null; then
  r18_ok "R18-c c5-ok all-absent good path restarts the legacy trio rc0"
else
  r18_bad "R18-c c5-ok legacy trio restart missing: $(cat "$RC/trace-c5-ok" 2>/dev/null)"
fi
if grep -qF "systemctl --user stop" "$RC/trace-c5-ok" 2>/dev/null; then
  r18_bad "R18-c c5-ok the filtered absent units produced a stop call"
else
  r18_ok "R18-c c5-ok the real stop_together filtered every absent/masked unit -> zero stop calls"
fi
for u in spawn-node-gateway.service spawn-jev-relay.service \
  spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service \
  spawn-node-gw.service spawn-node-out.service spawn-core.socket spawn-core.service; do
  # -e: the pattern starts with "--value"; ugrep/GNU grep both need -e/-- here.
  if grep -qF -e "--value $u" "$RC/trace-c5-ok" 2>/dev/null; then
    r18_ok "R18-c c5-ok unconditional ordering sampled $u"
  else
    r18_bad "R18-c c5-ok never sampled unit state for $u"
  fi
done
for f in "$RC"/unread-*.env; do chmod 600 "$f" 2>/dev/null || true; done

# === R18-d: the unchanged R17-2 pre_resolved latch cases on the REAL RBU ===
: > "$R18_TRACE"; r18_read_calls=0
r18_rc=0
restart_legacy_rollback_units "" "" "" || r18_rc=$?
r18_eq 1 "$r18_rc" "R18-d empty-all pre-resolved call returns 1 fail-closed"
r18_eq 0 "$r18_read_calls" "R18-d empty-all calls read_unit_env_setting ZERO times"
r18_trace_absent "SYSTEMCTL" "R18-d empty-all returns before any systemctl restart"
r18_trace_absent "WAIT_HTTP" "R18-d empty-all returns before any readiness wait"

: > "$R18_TRACE"; r18_read_calls=0
r18_rc=0
restart_legacy_rollback_units "127.0.0.1:8787" "" "" || r18_rc=$?
r18_eq 1 "$r18_rc" "R18-d serve-only with empty gw/jev returns 1 when the gw restart is rc0"
r18_eq 0 "$r18_read_calls" "R18-d pre-resolved empty gw never triggers a late read"
r18_trace_has "WAIT_HTTP spawn-serve.service 127.0.0.1:8787 / 1" \
  "R18-d the pre-resolved serve address is used for its readiness wait"
r18_trace_has "SYSTEMCTL --user restart spawn-node-gateway.service" \
  "R18-d the gateway is restarted and its rc=0 branch is entered"
r18_trace_absent "WAIT_HTTP spawn-node-gateway.service" \
  "R18-d the empty pre-resolved gw fails before the gateway readiness wait"
r18_trace_absent "SYSTEMCTL --user restart spawn-jev-relay.service" \
  "R18-d the empty gw aborts before the jev restart"

: > "$R18_TRACE"; r18_read_calls=0
r18_rc=0
restart_legacy_rollback_units || r18_rc=$?
r18_eq 0 "$r18_rc" "R18-d zero-arg call (R15-2 path) still completes rc0"
r18_eq 3 "$r18_read_calls" "R18-d zero-arg call performs the three in-function reads (serve/gw/jev)"
r18_eq 3 "$(grep -c '^READ_ENV' "$R18_TRACE")" "R18-d trace records exactly three READ_ENV calls"
r18_trace_has "WAIT_HTTP spawn-node-gateway.service 127.0.0.1:18096 / 1" \
  "R18-d zero-arg gw wait uses the in-function-resolved address"
r18_trace_has "WAIT_HTTP spawn-jev-relay.service 127.0.0.1:8790 /healthz 1 200" \
  "R18-d zero-arg jev wait uses the in-function-resolved address and /healthz 200"
r18_trace_has "RESTART_PATH spawn-node-gateway.path" "R18-d zero-arg reaches the gateway path watcher restart"
r18_trace_has "RESTART_PATH spawn-jev-relay.path" "R18-d zero-arg reaches the jev path watcher restart"

if [ "$r18_fail" -ne 0 ]; then
  echo "r18-selftest: FAILURES above ($r18_fail), assertions run=$r18_n"
  exit 1
fi
echo "r18-selftest: all $r18_n R18 teeth passed (R18-a false-path unconditional reads + always-grouped stops/order; R18-b mid-stop latch + positional RBU with zero late reads; R18-c real-source chmod000/FIFO fail-closed x4 + all-absent happy child; R18-d R17-2 latch cases)"
R18SELF
chmod +x "$r5_tmpd/r18-selftest.sh"
check "R18 behavioral: R18-a..R18-d Mac24 Codex High CR R17 sole-P1 closure teeth against the REAL extracted stop/restart_legacy/rbu bodies plus a REAL deploy.sh-sourcing child (a false path: 3 unconditional reads, one sample, exact grouped vectors, zero marker/RBU, strict order; b mid-stop gw latch -> marker + positional RBU 3 addrs + zero late reads + marker clear; c real chmod-000/FIFO bad serve/gw/jev -> rc1 exact diagnostic with zero stops/restarts/marker and an all-absent good rc0 child; d unchanged R17-2 empty/0-arg latch cases)" \
  bash "$r5_tmpd/r18-selftest.sh" "$r5_tmpd/r18-work" "$repo" "$r5_tmpd/r18-stop.fn" "$r5_tmpd/r18-rbu.fn" "$r5_tmpd/r18-legacy.fn"

# --- R18 outer static/docs/test pins ----------------------------------------
check "R18 README pin: the Round 18 note states the exact final ordering and the R18-a..R18-d teeth" \
  bash -c '
    t=$(tr "\n" " " < "$1" | tr -s " ")
    for p in "Round 18 (Mac24 Codex High CR R17 closure)" "R18-a..R18-d" "UNCONDITIONALLY" "takes NO preflight argument" "ALWAYS issued" "R18-a" "R18-b" "R18-c" "R18-d" "restart_legacy_rollback_units \"\$serve_addr\" \"\$gw_addr\" \"\$jev_addr\"" "phase2_stopped=1"; do
      printf "%s" "$t" | grep -qF "$p" || { echo "R18 README missing token: $p" >&2; exit 1; }
    done
  ' _ "$r10_readme"
check "R18 test pin: the R18 embedded suite, its real-source child heredoc and its invocation are all present in test-deploy.sh" \
  bash -c 'grep -qF "cat > \"\$r5_tmpd/r18-selftest.sh\" <<'"'"'R18SELF'"'"'" "$1" && grep -qF "<<'"'"'R18REALCHILD'"'"'" "$1" && grep -qF "bash \"\$r5_tmpd/r18-selftest.sh\"" "$1"' _ "${BASH_SOURCE[0]}"
check "R18 scope/contract pin: deploy.sh carries the R18 marker and no R17 carry call; README carries the Round 18 banner; the test file carries the R18 matrix" \
  bash -c '
    repo=$1
    grep -qF "R18 P1" "$repo/deploy/deploy.sh" || exit 1
    ! grep -qF "stop_phase2_units_if_active \"\$rollback_needed\"" "$repo/deploy/deploy.sh" || exit 1
    grep -qF "Round 18 (Mac24 Codex High CR R17 closure)" "$repo/deploy/systemd/README.md" || exit 1
    grep -qF "R18-a..R18-d" "$repo/deploy/test-deploy.sh" || exit 1
  ' _ "$repo"

echo "== R10 static pins done =="

rm -rf "$r5_tmpd"

# SPAWN_DEPLOY_TEST_URL_FILE names another file holding the test server's URL
# (a reviewer's own server; the file, never the URL, goes in the environment).
test_url_file=${SPAWN_DEPLOY_TEST_URL_FILE:-$real_home/.config/spawn/test-database.url}
if [ "${SPAWN_TEST_DEPLOY_OFFLINE_ONLY-}" = 1 ] || [ ! -f "$test_url_file" ] || [ ! -d "$repo/web/node_modules" ]; then
  echo "skip: full PG/build E2E deploy suite (need $test_url_file and $repo/web/node_modules)"
  echo
  if [ "$failures" -eq 0 ]; then echo "test-deploy: all passed"; else echo "test-deploy: $failures failed"; exit 1; fi
  exit 0
fi
test_url=$(cat "$test_url_file")
case $test_url in *:15433/*) die "the test URL names port 15433, the live database" ;; esac
db=spawn_deploy_test_$$
live_url=${test_url%/*}/$db
with_db "$test_url" psql -XAtq -v ON_ERROR_STOP=1 -c "CREATE DATABASE $db" >/dev/null
missions=$live/missions/spawn.git
mkdir -p "$live/bin" "$live/backups" "$scratch/tmp" "$scratch/fakebin"
# A comment, a blank line and a plain NAME=value too: what check_env_file
# accepts, so every deploy below passes it.
{
  printf '# the fake live spawn.env\n\n'
  printf "SPAWN_DATABASE_URL='%s'\\n" "$live_url"
  printf '  # an indented comment\nSPAWN_DEPLOY_TEST_PLAIN=plain-value\n'
} >"$live/spawn.env"
chmod 600 "$live/spawn.env"
cat >"$live/bin/spawn" <<'EOF'
#!/bin/sh
# The stand-in the first deploy replaces.
case "$1" in mission) echo '{"missions":0}' ;; esac
EOF
chmod 755 "$live/bin/spawn"

export SYSTEMCTL_LOG=$scratch/systemctl.log
: >"$SYSTEMCTL_LOG"
cat >"$scratch/fakebin/systemctl" <<'EOF'
#!/bin/sh
# SYSTEMCTL_FAIL="<arguments>=<status>": that one call fails with <status>.
# This host has no spawn-model-relay unit (the README installs relays by
# hand): systemctl says so with status 5, as it does for "Unit not found".
# Nor a spawn-node-gateway unit, unless FAKE_GATEWAY_INSTALLED is set.
echo "$*" >>"$SYSTEMCTL_LOG"
[ -z "${SYSTEMCTL_TIMES-}" ] || echo "$(date +%s.%N) $*" >>"$SYSTEMCTL_TIMES"
# FAKE_STOP_DRAINS: the unit's stop is a drain (SPAWN_INTEGRATE_TERM=drain):
# it holds the caller unless the main process was killed before it, and a
# stop that drained says so in $SYSTEMCTL_LOG.drained.
case "$*" in "--user stop spawn-integrate")
  [ -z "${FAKE_STOP_DRAINS-}" ] ||
    grep -qx -- "--user kill --kill-whom=main --signal=SIGKILL spawn-integrate" "$SYSTEMCTL_LOG" || {
    echo "$*" >>"$SYSTEMCTL_LOG.drained"
    sleep 600
  }
  ;;
esac
# FAKE_INTEGRATOR_INACTIVE: the integrator unit is not running.
# FAKE_INTEGRATOR_PID: the integrator's main pid (else none: no warm-up).
# FAKE_MAINPID_SEQ="4242 4243" plus FAKE_MAINPID_SEQ_STATE=<file>: successive
# MainPID calls return the next token (the R3 mode-change-before-stop test);
# after the sequence is exhausted the FAKE_INTEGRATOR_PID value is used.
case "$*" in "--user show -p MainPID --value spawn-integrate")
  if [ -n "${FAKE_MAINPID_SEQ-}" ]; then
    seq_state=${FAKE_MAINPID_SEQ_STATE:-/tmp/fake-mainpid-seq.state}
    seq_n=0; [ -f "$seq_state" ] && seq_n=$(cat "$seq_state" 2>/dev/null || echo 0)
    seq_pid=$(printf '%s\n' $FAKE_MAINPID_SEQ | sed -n "$((seq_n + 1))p")
    [ -n "$seq_pid" ] || seq_pid="${FAKE_INTEGRATOR_PID-}"
    echo $((seq_n + 1)) >"$seq_state"
    [ -n "$seq_pid" ] && echo "$seq_pid"
  else
    [ -z "${FAKE_INTEGRATOR_PID-}" ] || echo "$FAKE_INTEGRATOR_PID"
  fi ;;
esac
# R6-2: TimeoutStopUSec span for effective_units_stop_secs. FAKE_TIMEOUT_STOP_USEC
# drives the parser teeth ("2h 1min", "1min 30s", "500ms", "bogus", "infinity");
# unset -> empty stdout, which deploy.sh treats as the shipped 7260 default.
case "$*" in "--user show -p TimeoutStopUSec --value spawn-integrate")
  printf '%s\n' "${FAKE_TIMEOUT_STOP_USEC-}" ;;
esac
case "$*" in "--user is-active --quiet spawn-integrate")
  # R5 heavy inactive beat: FAKE_ACTIVE_SEQ="0 3" plus FAKE_ACTIVE_SEQ_STATE
  # makes successive is-active calls return the next exit status (the
  # decision-time read is active, the stop re-verify finds the unit gone).
  if [ -n "${FAKE_ACTIVE_SEQ-}" ]; then
    active_state=${FAKE_ACTIVE_SEQ_STATE:-/tmp/fake-active-seq.state}
    active_n=0; [ -f "$active_state" ] && active_n=$(cat "$active_state" 2>/dev/null || echo 0)
    active_rc=$(printf '%s\n' $FAKE_ACTIVE_SEQ | sed -n "$((active_n + 1))p")
    echo $((active_n + 1)) >"$active_state"
    exit "${active_rc:-0}"
  fi
  [ -z "${FAKE_INTEGRATOR_INACTIVE-}" ] || exit 3
  ;;
esac
case "$*" in "--user is-active --quiet spawn-core.service" | "--user is-active --quiet spawn-node-edge.service" | "--user is-active --quiet spawn-node-gw.service" | "--user is-active --quiet spawn-node-out.service")
  [ -n "${FAKE_PHASE2_ACTIVE-}" ] || exit 3
  ;;
esac
case "${SYSTEMCTL_FAIL-}" in "$*="*) exit "${SYSTEMCTL_FAIL##*=}" ;; esac
case "$*" in "--user try-restart spawn-model-relay") exit 5 ;; esac
case "$*" in "--user try-restart spawn-node-gateway") [ -n "${FAKE_GATEWAY_INSTALLED-}" ] || exit 5 ;; esac
EOF
real_git=$(command -v git)
cat >"$scratch/fakebin/git" <<EOF
#!/bin/sh
# DEPLOY_TEST_AFTER_PUSH=kill: the deploy dies outright right after its push
# (no trap runs); =fail: the push "fails" after it landed. GIT_ARGV_LOG=<file>:
# every git command line of the deploy, one per line.
[ -z "\${GIT_ARGV_LOG-}" ] || echo "\$*" >>"\$GIT_ARGV_LOG"
if [ "\${1-}" = push ] && [ -n "\${DEPLOY_TEST_AFTER_PUSH-}" ]; then
  "$real_git" "\$@" || exit
  case \$DEPLOY_TEST_AFTER_PUSH in
  kill) kill -KILL "\$PPID" ;;
  esac
  exit 1
fi
exec "$real_git" "\$@"
EOF
chmod 755 "$scratch/fakebin/systemctl" "$scratch/fakebin/git"

# The checkout to deploy: HEAD plus a commit that adds UI config files the
# build must never run (each throws when loaded), with untracked files that a
# build of the checkout itself would pick up (cargo reads
# .cargo/config.toml, vite copies public/).
commit() { git -C "$1" -c user.name=test -c user.email=test@localhost commit -q -m "$2"; }
checkout=$scratch/checkout
git clone -q --shared --no-checkout "$repo" "$checkout"
git -C "$checkout" checkout -q --detach "$(git -C "$repo" rev-parse HEAD)"
for config in vite.config.js postcss.config.js; do
  echo "throw new Error(\"the planted web/$config ran\");" >"$checkout/web/$config"
done
git -C "$checkout" add web/vite.config.js web/postcss.config.js
commit "$checkout" "web: config files the deploy must not load"
head=$(git -C "$checkout" rev-parse HEAD)
base=$(git -C "$checkout" rev-parse HEAD~1)
ln -s "$(readlink -f "$repo/web/node_modules")" "$checkout/web/node_modules"
mkdir -p "$checkout/.cargo" "$checkout/web/public"
build_id=5370617766537472617921
printf '[build]\nrustflags = ["-C", "link-arg=-Wl,--build-id=0x%s"]\n' "$build_id" >"$checkout/.cargo/config.toml"
echo stray >"$checkout/web/public/stray.txt"

git init -q --bare -b main "$missions"
git -C "$checkout" push -q "$missions" "$base:refs/heads/main"
verdict=$scratch/verdict.json
# verdict_over <main>: the gate's verdict for HEAD over that main.
verdict_over() {
  jq -n --arg c "$head" --arg b "$1" '{verdict: "accepted", candidate: $c, base: $b}' >"$verdict"
}
verdict_over "$base"

main() { git --git-dir="$missions" rev-parse main; }
# spawn_live <args>: the installed binary against the fake live database
# (its URL read from spawn.env, never on a command line).
spawn_live() { (set -a && . "$live/spawn.env" && set +a && "$live/bin/spawn" "$@"); }
# The owner's active hold on the missions repo (its event id), empty if none.
missions_hold() {
  spawn_live mission list |
    jq -r --arg s "$missions" '[.holds[]? | select(.source == $s)] | first | .hold // empty'
}
# hold_missions: deploy/hold.sh, run from the checkout as the owner would.
hold_missions() {
  (cd "$checkout" && SPAWN_LIVE="$live" bash deploy/hold.sh "$head") >"$scratch/hold.out" 2>&1
}
# deploy [ENV=VALUE...]: run deploy.sh in $deploy_from (default the
# checkout); output in $out, status in $status.
deploy_from=$checkout
landed=""
on_main=""
deploy() {
  guard_home
  out=$scratch/deploy.out
  set +e
  if [ -n "$on_main" ]; then
    set -- "$@" bash "${TEST_DEPLOY_SCRIPT:-deploy/deploy.sh}" --main
  else
    set -- "$@" bash "${TEST_DEPLOY_SCRIPT:-deploy/deploy.sh}" ${landed:+--landed} "$verdict"
  fi
  (cd "$deploy_from" && env SPAWN_LIVE="$live" TMPDIR="$scratch/tmp" PATH="$scratch/fakebin:$PATH" "$@") >"$out" 2>&1
  status=$?
  set -e
  sed 's/^/  | /' "$out"
}

echo "== the disk guard"
deploy SPAWN_DEPLOY_MIN_FREE_GB=1000000
check "refused" [ "$status" -ne 0 ]
check "says how much is free and needed" grep -q "GB free, the deploy needs 1000000" "$out"
check "before any backup" [ -z "$(ls "$live/backups")" ]
check "before touching a service" [ ! -s "$SYSTEMCTL_LOG" ]

# finished: every deploy.finished in the fake live database, oldest first,
# one per line: `<ok> <by> <head> <reason>`.
finished() {
  with_db "$live_url" psql -XAtq -F ' ' -c "select r ->> 'ok', r ->> 'by', r ->> 'head', r ->> 'reason'
      from (select kind -> 'detail' -> 'record' as r, session_seq from spawn_events
             where session_id = 'session_control'
               and kind -> 'detail' -> 'record' ->> 'type' = 'deploy.finished') d
     order by session_seq" 2>/dev/null
}

echo "== the deploy lock"
# -o: the lock stays with flock itself, not with sleep, so killing flock
# releases it.
flock -o "$live/deploy.lock" sleep 120 &
holder=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
  flock -n "$live/deploy.lock" true || break
  sleep 0.2
done
deploy
pkill -P "$holder" 2>/dev/null || true
kill "$holder" 2>/dev/null || true
wait "$holder" 2>/dev/null || true
check "the lock is free again" flock -n "$live/deploy.lock" true
check "refused while another deploy holds the lock" [ "$status" -ne 0 ]
check "says so" grep -q "another deploy holds $live/deploy.lock" "$out"
check "before any backup" [ -z "$(ls "$live/backups")" ]
check "before touching a service" [ ! -s "$SYSTEMCTL_LOG" ]

echo "== a spawn.env line systemd's EnvironmentFile reads differently"
cp -p "$live/spawn.env" "$scratch/spawn.env.before-check"
env_lines=$(wc -l <"$live/spawn.env")
bad_lines=(
  "export|export SECRET_KEY=do_not_leak|begins with 'export '"
  "space-indented export|  export SECRET_KEY=do_not_leak|begins with 'export '"
  "tab-indented export|"$'\t'"export SECRET_KEY=do_not_leak|begins with 'export '"
  "no NAME=|SECRET_KEY do_not_leak|not NAME=value"
  "CRLF|SECRET_KEY=do_not_leak"$'\r'"|ends in a carriage return"
  "unquoted space|SECRET_KEY=foo secret_leak_word|an unquoted value with whitespace"
  "unquoted \$(...)|SECRET_KEY=\$(do_not_leak)|an unquoted value with whitespace"
  "\$ in double quotes|SECRET_KEY=\"do_not_\$leak\"|opens a double quote"
  "comment ending in a backslash|# do_not_leak SECRET_KEY \\|ends in a backslash"
)
for bad in "${bad_lines[@]}"; do
  IFS='|' read -r what line words <<<"$bad"
  cp -p "$scratch/spawn.env.before-check" "$live/spawn.env"
  printf '%s\n# after\n' "$line" >>"$live/spawn.env"
  : >"$SYSTEMCTL_LOG"
  deploy
  check "$what: refused (status $status)" [ "$status" -ne 0 ]
  check "$what: names the file and the line" grep -qF "$live/spawn.env:$((env_lines + 1)): " "$out"
  check "$what: says why" grep -qF -- "$words" "$out"
  check "$what: not a byte of the name or the value in the output" \
    bash -c '! grep -qF -e SECRET_KEY -e do_not_leak -e secret_leak_word -e "foo " "$1"' _ "$out"
  check "$what: before any backup" [ -z "$(ls "$live/backups")" ]
  check "$what: before touching a service" [ ! -s "$SYSTEMCTL_LOG" ]
done
cp -p "$scratch/spawn.env.before-check" "$live/spawn.env"

echo "== a HEAD that tracks files under node_modules/"
planted=$scratch/planted
git -c advice.detachedHead=false clone -q --shared "$checkout" "$planted"
mkdir -p "$planted/web/node_modules/.bin"
printf '#!/bin/sh\necho planted tsc\n' >"$planted/web/node_modules/.bin/tsc"
git -C "$planted" add -f web/node_modules/.bin/tsc
commit "$planted" "web: a planted tsc"
planted_head=$(git -C "$planted" rev-parse HEAD)
jq -n --arg c "$planted_head" --arg b "$base" '{verdict: "accepted", candidate: $c, base: $b}' >"$verdict"
deploy_from=$planted
deploy
deploy_from=$checkout
verdict_over "$base"
check "refused" [ "$status" -ne 0 ]
check "names the file" grep -q "HEAD tracks files under node_modules/ (web/node_modules/.bin/tsc" "$out"
check "before any backup" [ -z "$(ls "$live/backups")" ]
check "before touching a service" [ ! -s "$SYSTEMCTL_LOG" ]
rm -rf "$planted"

echo "== the sandbox"
check "deploy.sh builds both in the sandbox" \
  [ "$(grep -c '^sandbox_run "\$export_dir' "$repo/deploy/deploy.sh")" -eq 2 ]
check "the sandbox unshares the network" grep -q -- '--unshare-net' "$repo/scripts/sandbox.sh"
interfaces=$(bash -c '. "$1/scripts/sandbox.sh"; sandbox_run / cat /proc/net/dev' _ "$repo" |
  awk -F: 'NR > 2 { gsub(/ /, "", $1); print $1 }' | sort | tr '\n' ' ')
check "inside, the only interface is lo (got: $interfaces)" [ "$interfaces" = "lo " ]
check "inside, a TCP connect to 1.1.1.1 fails" \
  bash -c '. "$1/scripts/sandbox.sh"; ! sandbox_run / bash -c "exec 3<>/dev/tcp/1.1.1.1/53" 2>/dev/null' _ "$repo"
check "outside, the same connect succeeds (the check above means something)" \
  bash -c 'timeout 5 bash -c "exec 3<>/dev/tcp/1.1.1.1/53"'
check "inside, ~/.config is hidden" \
  bash -c '. "$1/scripts/sandbox.sh"; sandbox_run / test ! -e "$HOME/.config"' _ "$repo"

echo "== a failure before the install"
cp "$live/bin/spawn" "$scratch/stand-in"
deploy SYSTEMCTL_FAIL="--user stop spawn-integrate=1"
check "failed (status $status)" [ "$status" -ne 0 ]
check "the planted UI configs did not run" bash -c '! grep -q "the planted web/" "$1"' _ "$out"
check "the live binary is untouched" cmp -s "$live/bin/spawn" "$scratch/stand-in"
check "no rollback copy was written" [ ! -e "$live/bin/spawn.prev" ]
check "no UI was installed" [ ! -e "$live/web" ]
check "nothing is left staged" bash -c '[ ! -e "$1/bin/spawn.staged" ] && [ ! -e "$1/web.staged" ]' _ "$live"
check "no spawn-hc binary was installed" [ ! -e "$live/bin/spawn-hc" ]
check "no spawn-hc rollback copy was written" [ ! -e "$live/bin/spawn-hc.prev" ]
check "no spawn-hc binary is left staged" [ ! -e "$live/bin/spawn-hc.staged" ]
check "no node gateway binary was installed" [ ! -e "$live/bin/spawn-node-gateway" ]
check "no node gateway rollback copy was written" [ ! -e "$live/bin/spawn-node-gateway.prev" ]
check "no node gateway binary is left staged" [ ! -e "$live/bin/spawn-node-gateway.staged" ]
check "main did not move" [ "$(main)" = "$base" ]
check "no controller was made current" [ ! -e "$live/controllers/spawn" ]
check "the services restarted" grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$SYSTEMCTL_LOG"
: >"$SYSTEMCTL_LOG"

echo "== a deploy killed right after its push"
deploy DEPLOY_TEST_AFTER_PUSH=kill
check "it died (status $status)" [ "$status" -eq 137 ]
check "main moved to HEAD" [ "$(main)" = "$head" ]
check "deploy.pending holds the move" [ "$(cat "$live/deploy.pending" 2>/dev/null)" = "$base $head" ]
check "the integrator was stopped and the services not restarted" \
  bash -c 'grep -qx -- "--user stop spawn-integrate" "$1" && ! grep -q "restart spawn-loop" "$1"' _ "$SYSTEMCTL_LOG"
check "the real binary is installed" "$live/bin/spawn" version
check "the untracked .cargo/config.toml did not reach the binary" \
  bash -c '! readelf -n "$1" | grep -qi "$2"' _ "$live/bin/spawn" "$build_id"
check "the untracked web/public/stray.txt did not reach the UI" [ ! -e "$live/web/stray.txt" ]
check "the UI is installed (the planted vite.config.js and postcss.config.js did not run)" \
  [ -f "$live/web/index.html" ]
check "spawn.prev is the binary it replaced" cmp -s "$live/bin/spawn.prev" "$scratch/stand-in"
check "the node gateway binary is installed" \
  bash -c '"$1" --help | grep -q "^usage: spawn-node-gateway"' _ "$live/bin/spawn-node-gateway"
check "the untracked .cargo/config.toml did not reach spawn-node-gateway" \
  bash -c '! readelf -n "$1" | grep -qi "$2"' _ "$live/bin/spawn-node-gateway" "$build_id"
check "first install of spawn-node-gateway writes no .prev" [ ! -e "$live/bin/spawn-node-gateway.prev" ]
check "the spawn-hc binary is installed" \
  bash -c '"$1" --version | grep -q "^hc "' _ "$live/bin/spawn-hc"
check "the untracked .cargo/config.toml did not reach spawn-hc" \
  bash -c '! readelf -n "$1" | grep -qi "$2"' _ "$live/bin/spawn-hc" "$build_id"
check "first install of spawn-hc writes no .prev" [ ! -e "$live/bin/spawn-hc.prev" ]
check "the controller is HEAD's tree" \
  bash -c '[ "$(cat "$1/controllers/spawn/.controller")" = "$2" ] && [ -f "$1/controllers/spawn/scripts/rsi/gate.sh" ]' _ "$live" "$head"
check "the controller carries the release spawn-gate at bin/spawn-gate" \
  bash -c '[ -f "$1/controllers/spawn/bin/spawn-gate" ] && [ -x "$1/controllers/spawn/bin/spawn-gate" ]' _ "$live"
check "the controller's bin/spawn-gate is the built gate binary" \
  bash -c '"$1/controllers/spawn/bin/spawn-gate" --version | grep -qx "spawn-gate [0-9]*\.[0-9]*\.[0-9]*"' _ "$live"
check "the controller has the UI's node_modules" [ -x "$live/controllers/spawn/web/node_modules/.bin/vite" ]
check "the untracked web/public/stray.txt did not reach the controller" \
  [ ! -e "$live/controllers/spawn/web/public/stray.txt" ]

echo "== the owner's hold before the gate (deploy/hold.sh)"
spawn_live mission add --text "test-deploy: the Spawn mission" --source "$missions" >/dev/null
: >"$SYSTEMCTL_LOG"
hold_missions
sed 's/^/  | /' "$scratch/hold.out"
held=$(missions_hold)
check "deploy/hold.sh holds the missions repo (hold ${held:-none})" [ -n "$held" ]
check "at its main, printed for the gate" grep -q "held landings on $missions at main $(main)" "$scratch/hold.out"
check "the integrator was not touched" [ ! -s "$SYSTEMCTL_LOG" ]

echo "== the next deploy completes it (the model relay's unit is not installed)"
# Main is HEAD now: the operator runs the gate again, over it.
verdict_over "$head"
: >"$SYSTEMCTL_LOG"
mkdir -p "$scratch/scanner" "$scratch/redact"
printf '# an older collector\n' >"$scratch/scanner/secret-values.py"
printf '# an older collector\n' >"$scratch/redact/secret-values.py"
deploy
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "the value collector is installed beside the binary" \
  cmp -s "$checkout/scripts/redact/secret-values.py" "$live/bin/secret-values.py"
check "the location emitter is installed beside the binary" \
  cmp -s "$checkout/scripts/redact/emit-locations.py" "$live/bin/emit-locations.py"
check "the push scan's older copy is replaced" \
  cmp -s "$checkout/scripts/redact/secret-values.py" "$scratch/scanner/secret-values.py"
check "the redaction's root-owned copy is only said to differ" \
  bash -c 'grep -q "redact/secret-values.py differs from the deployed collector" "$1" && grep -qx "# an older collector" "$2"' \
  _ "$out" "$scratch/redact/secret-values.py"
check "the missing root-owned emitter is advised without failing deploy" \
  grep -q "redact/emit-locations.py is missing" "$out"
check "released the owner's hold" [ -z "$(missions_hold)" ]
check "says so" grep -q "released the owner's hold $held on $missions" "$out"
check "says the relay unit is not installed" grep -q "installed model-relay.py (unit spawn-model-relay is not installed" "$out"
check "both relay scripts are installed" \
  bash -c 'cmp -s "$1/scripts/jev-relay.py" "$2/jev-relay.py" && cmp -s "$1/scripts/model-relay.py" "$2/model-relay.py"' _ "$checkout" "$live/bin"
check "the same build again keeps spawn.prev the binary it replaced" cmp -s "$live/bin/spawn.prev" "$scratch/stand-in"
check "the same UI again leaves no web.prev of itself" [ ! -e "$live/web.prev" ]
check "completed the pending deploy" grep -q "completed the pending deploy: main $base -> $head" "$out"
check "the controller stays HEAD's" [ "$(readlink "$live/controllers/spawn")" = "spawn-$head" ]
check "deploy.pending is gone" [ ! -e "$live/deploy.pending" ]
check "the integrator was stopped, started, and the services restarted" \
  bash -c 'grep -qx -- "--user stop spawn-integrate" "$1" && grep -qx -- "--user start spawn-integrate" "$1" &&
    grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$1"' _ "$SYSTEMCTL_LOG"
check "the export is removed" bash -c '! compgen -G "$1/spawn-deploy-export-*" >/dev/null' _ "$scratch/tmp"
check "the same node gateway again is not restarted" \
  bash -c '! grep -q "try-restart spawn-node-gateway" "$1"' _ "$SYSTEMCTL_LOG"
check "the same node gateway again writes no .prev" [ ! -e "$live/bin/spawn-node-gateway.prev" ]
check "the same spawn-hc again writes no .prev" [ ! -e "$live/bin/spawn-hc.prev" ]

echo "== the node gateway: its binary installed, its unit try-restarted when installed"
# Main is HEAD and the verdict is over it: each deploy below builds the same
# commit again (the target is warm), so only the live gateway binary planted
# before it differs.
cp "$live/bin/spawn-node-gateway" "$scratch/real-gw"
printf '#!/bin/sh\necho old-gw\n' >"$scratch/old-gw"
chmod 755 "$scratch/old-gw"
# 1. Changed binary, unit not installed (exit 5): installed, nothing restarted.
cp "$scratch/old-gw" "$live/bin/spawn-node-gateway"
: >"$SYSTEMCTL_LOG"
deploy
check "changed gateway, unit not installed: succeeded (status $status)" [ "$status" -eq 0 ]
check "the gateway binary is replaced by the build" cmp -s "$live/bin/spawn-node-gateway" "$scratch/real-gw"
check "spawn-node-gateway.prev holds the replaced copy" cmp -s "$live/bin/spawn-node-gateway.prev" "$scratch/old-gw"
check "no spawn-hc binary is left staged" [ ! -e "$live/bin/spawn-hc.staged" ]
check "no node gateway binary is left staged" [ ! -e "$live/bin/spawn-node-gateway.staged" ]
check "try-restart was asked once" [ "$(grep -cx -- "--user try-restart spawn-node-gateway" "$SYSTEMCTL_LOG")" -eq 1 ]
check "says unit spawn-node-gateway is not installed" \
  grep -q "installed spawn-node-gateway (unit spawn-node-gateway is not installed: nothing restarted)" "$out"
check "the services' restart does not name the gateway" \
  bash -c 'grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$1" && ! grep -q "^--user restart .*spawn-node-gateway" "$1"' _ "$SYSTEMCTL_LOG"
# 2. Same binary, unit installed: no restart, the rollback copy stays.
: >"$SYSTEMCTL_LOG"
deploy FAKE_GATEWAY_INSTALLED=1
check "same gateway: succeeded (status $status)" [ "$status" -eq 0 ]
check "same gateway keeps spawn-node-gateway.prev" cmp -s "$live/bin/spawn-node-gateway.prev" "$scratch/old-gw"
check "same gateway is not try-restarted" \
  bash -c '! grep -q "try-restart spawn-node-gateway" "$1"' _ "$SYSTEMCTL_LOG"
# 3. Changed binary, unit installed: try-restarted, after the services.
cp "$scratch/old-gw" "$live/bin/spawn-node-gateway"
: >"$SYSTEMCTL_LOG"
deploy FAKE_GATEWAY_INSTALLED=1
check "changed gateway, unit installed: succeeded (status $status)" [ "$status" -eq 0 ]
check "the gateway binary is replaced by the build" cmp -s "$live/bin/spawn-node-gateway" "$scratch/real-gw"
check "spawn-node-gateway was try-restarted after the services" \
  bash -c 'awk "/^--user restart spawn-loop spawn-integrate spawn-serve\$/ { r = NR } /^--user try-restart spawn-node-gateway\$/ { g = NR } END { exit !(r && g > r) }" "$1"' _ "$SYSTEMCTL_LOG"
check "says it restarted" grep -q "installed spawn-node-gateway (spawn-node-gateway restarted)" "$out"
# 4. Changed binary, unit installed, the restart fails: live, and the deploy fails.
cp "$scratch/old-gw" "$live/bin/spawn-node-gateway"
: >"$SYSTEMCTL_LOG"
deploy FAKE_GATEWAY_INSTALLED=1 SYSTEMCTL_FAIL="--user try-restart spawn-node-gateway=1"
check "a failed gateway restart fails the deploy (status $status)" [ "$status" -ne 0 ]
check "says restarting spawn-node-gateway failed" grep -q "restarting spawn-node-gateway failed (exit 1)" "$out"
check "says the deploy is live" grep -q "the deploy is live at $head, but a relay or the node gateway did not restart" "$out"
check "the gateway binary is installed all the same" cmp -s "$live/bin/spawn-node-gateway" "$scratch/real-gw"
check "the services were restarted once, before it" \
  [ "$(grep -cx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$SYSTEMCTL_LOG")" -eq 1 ]
check "main stays HEAD" [ "$(main)" = "$head" ]
rm -f "$scratch/real-gw" "$scratch/old-gw"

echo "== spawn-hc: installed with .prev rotation on change"
cp "$live/bin/spawn-hc" "$scratch/real-hc"
printf '#!/bin/sh\necho old-hc\n' >"$scratch/old-hc"
chmod 755 "$scratch/old-hc"
cp "$scratch/old-hc" "$live/bin/spawn-hc"
: >"$SYSTEMCTL_LOG"
deploy
check "changed spawn-hc: succeeded (status $status)" [ "$status" -eq 0 ]
check "the spawn-hc binary is replaced by the build" cmp -s "$live/bin/spawn-hc" "$scratch/real-hc"
check "spawn-hc.prev holds the replaced copy" cmp -s "$live/bin/spawn-hc.prev" "$scratch/old-hc"
check "no spawn-hc binary is left staged" [ ! -e "$live/bin/spawn-hc.staged" ]
: >"$SYSTEMCTL_LOG"
deploy
check "same spawn-hc: succeeded (status $status)" [ "$status" -eq 0 ]
check "same spawn-hc keeps spawn-hc.prev" cmp -s "$live/bin/spawn-hc.prev" "$scratch/old-hc"
rm -f "$scratch/real-hc" "$scratch/old-hc"

echo "== a deploy failing after its push completes it on exit"
git --git-dir="$missions" update-ref refs/heads/main "$base"
hold_missions
held=$(missions_hold)
check "held again (hold ${held:-none})" [ -n "$held" ]
verdict_over "$base"
: >"$SYSTEMCTL_LOG"
deploy DEPLOY_TEST_AFTER_PUSH=fail
check "failed (status $status)" [ "$status" -ne 0 ]
check "released the owner's hold on its failure" [ -z "$(missions_hold)" ]
check "says so" grep -q "released the owner's hold $held on $missions" "$out"
check "main moved to HEAD" [ "$(main)" = "$head" ]
check "completed the pending deploy on exit" grep -q "completed the pending deploy: main $base -> $head" "$out"
check "deploy.pending is gone" [ ! -e "$live/deploy.pending" ]
check "the services restarted" grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$SYSTEMCTL_LOG"
check "the export is removed" bash -c '! compgen -G "$1/spawn-deploy-export-*" >/dev/null' _ "$scratch/tmp"

echo "== a pending deploy that main has moved past"
other=$(git -C "$checkout" rev-parse HEAD~2)
printf '%s %s\n' "$base" "$other" >"$live/deploy.pending"
: >"$SYSTEMCTL_LOG"
deploy
check "refused (status $status)" [ "$status" -ne 0 ]
check "says main is elsewhere, once" [ "$(grep -c "is pending, but the missions main is $head" "$out")" -eq 1 ]
check "deploy.pending stays" [ "$(cat "$live/deploy.pending")" = "$base $other" ]
check "the integrator is not left stopped" grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$SYSTEMCTL_LOG"

echo "== --landed: a HEAD the owner's gated push landed"
rm -f "$live/deploy.pending"
# outcome <state> <type> <verdict> <to> [source]: what `spawn mission push
# --gated --wait` prints, for the deploy to read.
outcome() {
  jq -n --arg st "$1" --arg ty "$2" --arg v "$3" --arg to "$4" --arg src "${5:-$missions}" --arg b "$base" \
    '{request: 7, source: $src, commit: $to, state: $st,
      outcome: {type: $ty, source: $src, from: $b, to: $to, request: 7, by: "human", verdict: $v}}' >"$verdict"
}
landed=1
check "main is HEAD, as the landing left it" [ "$(main)" = "$head" ]
for refused in "refused source.push_refused rejected $head|the owner's push is refused, not applied" \
  "applied source.moved accepted $base|the owner's push landed $base, HEAD is $head" \
  "applied source.moved none $head|landed without a gate's acceptance" \
  "applied source.moved accepted $head $scratch/elsewhere.git|not on $missions"; do
  set -- ${refused%%|*}
  outcome "$@"
  : >"$SYSTEMCTL_LOG"
  backups=$(ls "$live/backups" | wc -l)
  deploy
  check "refused: ${refused#*|} (status $status)" [ "$status" -ne 0 ]
  check "says so" grep -qF -- "${refused#*|}" "$out"
  check "before any backup" [ "$(ls "$live/backups" | wc -l)" -eq "$backups" ]
  check "before touching a service" [ ! -s "$SYSTEMCTL_LOG" ]
done
outcome applied source.moved accepted "$head"
git --git-dir="$missions" update-ref refs/heads/main "$base"
: >"$SYSTEMCTL_LOG"
deploy
check "refused when main is not the landed HEAD (status $status)" [ "$status" -ne 0 ]
check "says main moved since the landing" grep -q "the missions main is $base, not the landed $head" "$out"
check "before touching a service" [ ! -s "$SYSTEMCTL_LOG" ]
git --git-dir="$missions" update-ref refs/heads/main "$head"
: >"$SYSTEMCTL_LOG"
deploy
check "an accepted landing of HEAD deploys (status $status)" [ "$status" -eq 0 ]
check "says it was landed by the owner's gated push" grep -q "landed by the owner's gated push (request 7): no push, no move to record" "$out"
check "main stays HEAD" [ "$(main)" = "$head" ]
check "nothing is pending" [ ! -e "$live/deploy.pending" ]
check "the controller is HEAD's" [ "$(readlink "$live/controllers/spawn")" = "spawn-$head" ]
check "the services restarted" grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$SYSTEMCTL_LOG"
check "recorded how it ended: ok, by the owner" [ "$(finished | tail -n 1)" = "true owner $head " ]
landed=""

echo "== --main: the missions main a gate accepted (deploy-on-landing, #54)"
on_main=1
recorded=$(finished | wc -l)
git --git-dir="$missions" update-ref refs/heads/main "$base"
: >"$SYSTEMCTL_LOG"
backups=$(ls "$live/backups" | wc -l)
deploy
check "refused when HEAD is not the missions main (status $status)" [ "$status" -ne 0 ]
check "says so" grep -qF "the missions main is $base, not HEAD $head" "$out"
check "before any backup" [ "$(ls "$live/backups" | wc -l)" -eq "$backups" ]
check "before touching a service" [ ! -s "$SYSTEMCTL_LOG" ]
check "recorded the failure, by the landing" [ "$(finished | tail -n 1 | cut -d' ' -f1-3)" = "false landing $head" ]
git --git-dir="$missions" update-ref refs/heads/main "$head"
# A deploy's own move to HEAD names no verdict: no landing.
spawn_live mission moved --source "$missions" --from "$base" --to "$head" >/dev/null
deploy
check "refused for a main no gate-accepted landing names (status $status)" [ "$status" -ne 0 ]
check "says so" grep -qF "no gate-accepted landing of $head on $missions in the store" "$out"
check "before any backup" [ "$(ls "$live/backups" | wc -l)" -eq "$backups" ]
check "before touching a service" [ ! -s "$SYSTEMCTL_LOG" ]
check "the reason is on the record" \
  grep -qF "false landing $head no gate-accepted landing of $head" <<<"$(finished | tail -n 1)"
# A task of the mission on the missions repo, accepted by its gate and landed
# at HEAD: the integrator's records.
mission=$(with_db "$live_url" psql -XAtq -c "select id from mission_missions where sources ->> 0 = '$missions' order by id limit 1")
task=$(spawn_live task assign --mission "$mission" --kind ephemeral --worker w --brief "test-deploy: landed" | jq -r '.task')
with_db "$live_url" psql -XAtq -v ON_ERROR_STOP=1 \
  -c "select spawn_control_record(jsonb_build_object('type', 'task.landed', 'id', $task, 'from', '$base', 'to', '$head'))" >/dev/null
: >"$SYSTEMCTL_LOG"
deploy
check "a main whose landing the gate accepted deploys (status $status)" [ "$status" -eq 0 ]
check "says what landed it" grep -qE "HEAD $head is main, landed by task.landed \(event [0-9]+, task $task\): no push, no move to record" "$out"
check "main stays HEAD" [ "$(main)" = "$head" ]
check "nothing is pending" [ ! -e "$live/deploy.pending" ]
check "the services restarted" grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$SYSTEMCTL_LOG"
check "recorded: ok, by the landing" [ "$(finished | tail -n 1)" = "true landing $head " ]

echo "== the warm-up's unit runs gate.sh itself, not setsid (deploy/detach.sh)"
# The deploy reaches its warm-up: an integrator pid, and its gate environment
# file naming that pid first. A systemd-run first in PATH records what the
# deploy asks the user manager to run, and runs nothing.
mkdir -p "$scratch/fakebin-warm"
cat >"$scratch/fakebin-warm/systemd-run" <<'EOF'
#!/bin/sh
for arg in "$@"; do printf '%s\n' "$arg"; done >"$FAKE_SYSTEMD_RUN_LOG"
EOF
chmod 755 "$scratch/fakebin-warm/systemd-run"
printf 'SPAWN_INTEGRATE_PID=4242\0HOME=%s\0PATH=%s\0' "$scratch/warm-home" "$PATH" >"$scratch/gate-env"
# R2 P1-2B: the integrator's PID-stamped gate-mode record beside the env
# file says this warm-up's integrator runs its gates in systemd units, so
# integrator_uses_units takes the unit branch (exact "<pid> units" match).
printf '4242 units\n' >"$scratch/gate-env.mode"
deploy PATH="$scratch/fakebin-warm:$scratch/fakebin:$PATH" FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$scratch/gate-env" FAKE_SYSTEMD_RUN_LOG="$scratch/systemd-run.args"
check "the deploy succeeds (status $status)" [ "$status" -eq 0 ]
check "it starts its warm-up in a unit of its own" grep -q "base cache: warming it for $head in the unit spawn-warm-base-" "$out"
warm_ctl=$(readlink -f "$live/controllers/spawn")
warm_cmd=$(sed -n '/^--$/,$p' "$scratch/systemd-run.args" 2>/dev/null | tail -n +2 | tr '\n' ' ')
check "the unit's command is sh gate.sh --base-only <missions> <head> <scenarios> (got: $warm_cmd)" \
  [ "$warm_cmd" = "sh $warm_ctl/scripts/rsi/gate.sh --base-only $missions $head $warm_ctl/rsi/scenarios " ]
# This deploy's own record, which the lock checks below count from.
recorded=$((recorded + 1))
check "one record per deploy that held the lock" [ "$(finished | wc -l)" -eq $((recorded + 3)) ]
flock -o "$live/deploy.lock" sleep 120 &
holder=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
  flock -n "$live/deploy.lock" true || break
  sleep 0.2
done
deploy
pkill -P "$holder" 2>/dev/null || true
kill "$holder" 2>/dev/null || true
wait "$holder" 2>/dev/null || true
check "refused while another deploy holds the lock (status $status)" [ "$status" -ne 0 ]
check "and records nothing: the deploy holding it records its own" [ "$(finished | wc -l)" -eq $((recorded + 3)) ]
on_main=""

echo "== the warm-up outlives a deploy run by a oneshot unit (deploy/detach.sh, #54)"
# deploy/on-landing.sh runs deploy.sh in a oneshot unit, whose cgroup systemd
# stops when the tick exits; the warm-up (warm_base_cache) is started with
# detach_start. Here the same start, from a oneshot unit that exits at once
# after it, against a plain setsid child (what deploy.sh did before) as the
# control; and its environment came from the file, not argv.
if systemctl --user show-environment >/dev/null 2>&1; then
  detached=$scratch/detached-alive plain=$scratch/plain-alive unit=spawn-test-detach-$$
  # shellcheck disable=SC2016
  systemd-run --user --wait --quiet --collect -p Type=oneshot --unit "$unit-tick" \
    bash -c '. "$1/deploy/detach.sh"
      detach_assignments "$3.env" "WARM_SECRET=postgres://u:p@h/db" "QUOTED=a \"b\" c" &&
      detach_start "$2" "$3.log" "$3.env" sh -c "sleep 3; printf %s/%s \"\$WARM_SECRET\" \"\$QUOTED\" >$3" &&
      unlink "$3.env"' _ "$repo" "$unit" "$detached"
  # shellcheck disable=SC2016
  systemd-run --user --wait --quiet --collect -p Type=oneshot --unit "$unit-plain" \
    bash -c '(exec setsid sh -c "sleep 3; touch $1") & exit 0' _ "$plain"
  # The warm-up's shape: `sh <script> <args>` (deploy.sh), its output in its
  # log; and setsid in front, started as a unit's command, dies at once
  # (what every deploy's warm-up did until this check): detach_start refuses
  # it.
  probe=$scratch/warm-probe.sh shaped=$scratch/shaped-alive sid=$scratch/setsid-alive
  printf 'echo "probe started $1"\nsleep 3\necho "probe ended $1"\ntouch "$2"\n' >"$probe"
  # shellcheck disable=SC2016
  systemd-run --user --wait --quiet --collect -p Type=oneshot --unit "$unit-tick2" \
    bash -c '. "$1/deploy/detach.sh"
      detach_assignments "$3.env" "X=1" && detach_start "$2" "$3.log" "$3.env" sh "$4" one "$3" && unlink "$3.env"' \
    _ "$repo" "$unit-shaped" "$shaped" "$probe"
  set +e
  bash -c '. "$1/deploy/detach.sh"; detach_assignments "$3.env" "X=1"; detach_start "$2" "$3.log" "$3.env" setsid sh "$4" two "$3"' \
    _ "$repo" "$unit-refused" "$sid" "$probe" 2>"$scratch/refused.err"
  refused_status=$?
  set -e
  systemd-run --user --quiet --collect --unit "$unit-setsid" -p Type=exec \
    -p StandardOutput=append:"$sid.log" -p StandardError=append:"$sid.log" -- setsid sh "$probe" three "$sid" </dev/null
  sleep 5
  check "a warm-up of deploy.sh's shape (sh <script> ...) ran to its end" [ -e "$shaped" ]
  check "with its output in its log" grep -qx "probe ended one" "$shaped.log"
  check "detach_start refuses setsid in front (status $refused_status)" [ "$refused_status" -eq 2 ]
  check "and says why" grep -q "refused: setsid in front of the command" "$scratch/refused.err"
  check "starting no unit" bash -c "! systemctl --user is-active --quiet '$unit-refused'"
  check "setsid in front, as a unit's command, never reaches its end (the checks above mean something)" \
    bash -c "[ ! -e '$sid' ] && ! grep -q 'probe ended' '$sid.log' 2>/dev/null"
  rm -f "$sid.env"
  check "the detached warm-up outlived its oneshot unit" [ -e "$detached" ]
  check "with the environment of its file, quoting kept" \
    [ "$(cat "$detached" 2>/dev/null)" = 'postgres://u:p@h/db/a "b" c' ]
  check "and the file is gone" [ ! -e "$detached.env" ]
  check "a plain setsid child did not (the checks above mean something)" [ ! -e "$plain" ]
else
  echo "skip: no user manager here: the warm-up's own unit is not tested"
fi

echo "== the drain (objective 037)"
rm -f "$live/deploy.pending"
export SPAWN_CALLS=$scratch/spawn-calls.log DRAINED_AT=$scratch/drained-at SYSTEMCTL_TIMES=$scratch/systemctl-times.log
# installed <capable|old>: the installed binary behind a shim that logs its
# calls; "capable" also names --drain in its usage, as a binary with
# objective 037 does, and plays its drain (FAKE_DRAIN: "" a gate that
# records its verdict in FAKE_GATE_SECS, fail, hang, deaf: hangs and ignores
# TERM; FAKE_DRAIN_MOVES_MAIN=<commit>: a task lands it during the drain).
# A deploy that failed before its install left the shim in place: the
# binary behind it stays.
installed() {
  [ "$(head -c 2 "$live/bin/spawn")" = '#!' ] || cp "$live/bin/spawn" "$scratch/real-spawn"
  if [ "$1" = capable ]; then
    cat >"$live/bin/spawn" <<EOF
#!/bin/sh
# usage: spawn integrate [--once | --drain] [--root <dir>] [--gates <n>]
# CAS probe markers (the same literal usage text the R4 binary carries):
# spawn mission hold --source <path> [--reason <text>] [--if-unheld | --expect-hold <id>]
# spawn mission release --source <path> [--expect-hold <id>]
echo "\$*" >>"\$SPAWN_CALLS"
if [ "\${1-} \${2-}" = "integrate --drain" ]; then
  case "\${FAKE_DRAIN-}" in
  fail) echo "integrate: no integrator to drain" >&2; exit 1 ;;
  hang) exec sleep 600 ;;
  deaf) trap '' TERM; sleep 600 & echo "\$\$ \$!" >"\$DRAINED_AT"; wait; exit 0 ;;
  esac
  echo "integrate: asked integrator 4242 to drain; waiting for it to end"
  sleep "\${FAKE_GATE_SECS:-2}"
  [ -z "\${FAKE_DRAIN_MOVES_MAIN-}" ] ||
    "$real_git" --git-dir="$missions" update-ref refs/heads/main "\$FAKE_DRAIN_MOVES_MAIN"
  date +%s.%N >"\$DRAINED_AT"
  exit 0
fi
exec "$scratch/real-spawn" "\$@"
EOF
  elif [ "$1" = units ]; then
    # A binary of gate v2 step 2: its startup line names the units, and it
    # can drain too (it must not be asked to). The CAS marker comments make
    # the R4 hold_bin probe prefer this live shim; the CAS argv is forwarded
    # to the real R4 binary behind it.
    printf '#!/bin/sh\n# usage: spawn integrate [--once | --drain] [--root <dir>]\n# integrate: gates run in systemd user units (spawn-gate-*): a restart does not stop them\n# spawn mission hold --source <path> [--reason <text>] [--if-unheld | --expect-hold <id>]\n# spawn mission release --source <path> [--expect-hold <id>]\necho "$*" >>"$SPAWN_CALLS"\nexec "%s" "$@"\n' "$scratch/real-spawn" >"$live/bin/spawn"
  else
    # "old": deliberately NO --expect-hold/--if-unheld markers, so the R4
    # hold_bin routing skips this marker-free live shim and uses the
    # CAS-capable $live/bin/spawn.staged the deploy build copies before
    # hold_landings (the first-rollout path: old live binary, new staged).
    printf '#!/bin/sh\necho "$*" >>"$SPAWN_CALLS"\nexec "%s" "$@"\n' "$scratch/real-spawn" >"$live/bin/spawn"
  fi
  chmod 755 "$live/bin/spawn"
  : >"$SPAWN_CALLS"
  : >"$SYSTEMCTL_LOG"
  : >"$SYSTEMCTL_TIMES"
  rm -f "$DRAINED_AT"
  git --git-dir="$missions" update-ref refs/heads/main "$base"
  verdict_over "$base"
}
stop_at() { awk '$2 == "--user" && $3 == "stop" && $4 == "spawn-integrate" { print $1; exit }' "$SYSTEMCTL_TIMES"; }

echo "-- a binary that drains, with a gate running"
installed capable
deploy FAKE_GATE_SECS=3
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "asked the integrator to drain, once" [ "$(grep -cx -- "integrate --drain" "$SPAWN_CALLS")" -eq 1 ]
check "said what it waits for" grep -q "draining spawn-integrate: no new gate starts; waiting up to 3600 s" "$out"
check "passed the drain's own words on" grep -q "deploy:   integrate: asked integrator 4242 to drain" "$out"
check "said it drained" grep -q "drained: every gate that was running recorded its verdict" "$out"
drained=$(cat "$DRAINED_AT" 2>/dev/null || echo 0); stopped_at=$(stop_at)
check "stopped the unit after the drain ended, within its 10 s restart delay ($drained -> ${stopped_at:-none})" \
  awk -v d="$drained" -v s="${stopped_at:-0}" 'BEGIN { exit !(s >= d && s - d < 10) }'
check "main moved to HEAD" [ "$(main)" = "$head" ]
check "the services restarted" grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$SYSTEMCTL_LOG"

echo "-- a binary that cannot drain"
installed old
deploy
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "never ran --drain (so no SIGUSR1 reached anything)" bash -c '! grep -q -- "--drain" "$1"' _ "$SPAWN_CALLS"
check "says the stop loses the running gates" grep -q "the installed binary cannot drain" "$out"
check "stopped the integrator" grep -qx -- "--user stop spawn-integrate" "$SYSTEMCTL_LOG"
check "main moved to HEAD" [ "$(main)" = "$head" ]

echo "-- a binary whose gates run in units of their own (gate v2 step 2, R3 strict marker)"
# R3 P1-4: the units decision is the RUNNING integrator's PID-stamped
# "<pid> units" record matched against fake systemctl's MainPID; the shim's
# old units marker comment is deliberately irrelevant now.
units_mode_dir=$scratch/units-mode
mkdir -p "$units_mode_dir"
printf '4242 units\n' >"$units_mode_dir/gate-env.mode"
installed units
deploy FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$units_mode_dir/gate-env"
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "never ran --drain" bash -c '! grep -q -- "--drain" "$1"' _ "$SPAWN_CALLS"
check "says the gates keep running and are adopted" \
  grep -q "its gates run in systemd units of their own and keep running; the integrator that starts next adopts them" "$out"
check "names the verified MainPID from the marker" grep -q "strict marker match, MainPID 4242" "$out"
check "says nothing is lost" bash -c '! grep -q "running gates are lost" "$1"' _ "$out"
check "stopped the integrator" grep -qx -- "--user stop spawn-integrate" "$SYSTEMCTL_LOG"
check "main moved to HEAD" [ "$(main)" = "$head" ]

echo "-- R3 P1-4: no numeric MainPID despite a units marker fails closed to --drain"
missing_pid_dir=$scratch/missing-pid-mode
mkdir -p "$missing_pid_dir"
printf '4242 units\n' >"$missing_pid_dir/gate-env.mode"
installed capable
deploy FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID= \
  SPAWN_GATE_ENV_FILE="$missing_pid_dir/gate-env" FAKE_GATE_SECS=1
check "missing MainPID: deploy succeeded via the drain path (status $status)" [ "$status" -eq 0 ]
check "missing MainPID: exactly one --drain ran" \
  [ "$(grep -cx -- "integrate --drain" "$SPAWN_CALLS")" -eq 1 ]
check "missing MainPID: says it drains" grep -q "draining spawn-integrate" "$out"
check "missing MainPID: stopped the integrator" grep -qx -- "--user stop spawn-integrate" "$SYSTEMCTL_LOG"
check "missing MainPID: main moved to HEAD" [ "$(main)" = "$head" ]

echo "-- R3 P1-4: a stale units marker (pid does not match MainPID) fails closed to --drain"
stale_mode_dir=$scratch/stale-pid-mode
mkdir -p "$stale_mode_dir"
printf '9999 units\n' >"$stale_mode_dir/gate-env.mode"
installed capable
deploy FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$stale_mode_dir/gate-env" FAKE_GATE_SECS=1
check "stale marker: deploy succeeded via the drain path (status $status)" [ "$status" -eq 0 ]
check "stale marker: exactly one --drain ran" \
  [ "$(grep -cx -- "integrate --drain" "$SPAWN_CALLS")" -eq 1 ]
check "stale marker: says it drains" grep -q "draining spawn-integrate" "$out"
check "stale marker: stopped the integrator" grep -qx -- "--user stop spawn-integrate" "$SYSTEMCTL_LOG"
check "stale marker: main moved to HEAD" [ "$(main)" = "$head" ]

echo "-- a drain past its bound"
installed capable
hold_missions
held=$(missions_hold)
check "held (hold ${held:-none})" [ -n "$held" ]
start=$(date +%s)
deploy FAKE_DRAIN=hang SPAWN_DEPLOY_DRAIN_SECS=2
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "said the bound was reached" grep -q "the drain reached its bound (2 s)" "$out"
check "stopped the integrator" grep -qx -- "--user stop spawn-integrate" "$SYSTEMCTL_LOG"
check "waited the bound, not the drain's 600 s ($(($(date +%s) - start)) s in all)" [ $(($(date +%s) - start)) -lt 300 ]
check "main moved to HEAD" [ "$(main)" = "$head" ]
check "released the owner's hold" [ -z "$(missions_hold)" ]
check "says so" grep -q "released the owner's hold $held on $missions" "$out"

echo "-- a drain that ignores TERM at its bound (timeout's --kill-after)"
installed capable
start=$(date +%s)
deploy FAKE_DRAIN=deaf SPAWN_DEPLOY_DRAIN_SECS=2
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "said the bound was reached" grep -q "the drain reached its bound (2 s)" "$out"
check "the drain was killed, 30 s after its bound ($(($(date +%s) - start)) s in all)" \
  bash -c '[ "$1" -ge 32 ] && [ "$1" -lt 300 ]' _ "$(($(date +%s) - start))"
read -r drain_pid drain_child <"$DRAINED_AT" || true
check "the drain ran (pids ${drain_pid:-none} ${drain_child:-none})" [ -n "${drain_child-}" ]
check "nothing of the drain is left running" bash -c '! kill -0 "$1" 2>/dev/null && ! kill -0 "$2" 2>/dev/null' _ "${drain_pid:-0}" "${drain_child:-0}"
check "stopped the integrator" grep -qx -- "--user stop spawn-integrate" "$SYSTEMCTL_LOG"
check "main moved to HEAD" [ "$(main)" = "$head" ]

echo "-- a drain that fails"
installed capable
hold_missions
held=$(missions_hold)
check "held (hold ${held:-none})" [ -n "$held" ]
deploy FAKE_DRAIN=fail
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "said the drain failed and it stops as before" grep -q "the drain failed (exit 1): stopping the integrator as before" "$out"
check "stopped the integrator" grep -qx -- "--user stop spawn-integrate" "$SYSTEMCTL_LOG"
check "main moved to HEAD" [ "$(main)" = "$head" ]
check "released the owner's hold" [ -z "$(missions_hold)" ]
check "says so" grep -q "released the owner's hold $held on $missions" "$out"

echo "-- an integrator whose own bound is below the deploy's"
installed capable
deploy FAKE_GATE_SECS=1 SPAWN_INTEGRATE_DRAIN_SECS=60
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "warned before the drain" \
  bash -c 'grep -A99 "warning: the integrator.s own bound (SPAWN_INTEGRATE_DRAIN_SECS, 60 s) is below the deploy.s (3600 s)" "$1" | grep -q "draining spawn-integrate"' _ "$out"
check "asked the integrator to drain, once" [ "$(grep -cx -- "integrate --drain" "$SPAWN_CALLS")" -eq 1 ]
check "did not say every gate recorded its verdict" bash -c '! grep -q "every gate that was running recorded its verdict" "$1"' _ "$out"
check "said the drain ended, and by which bound it may have" grep -q "the drain ended, by the integrator's own bound or with every gate judged" "$out"
check "main moved to HEAD" [ "$(main)" = "$head" ]

echo "-- main moves during the drain"
installed capable
hold_missions
held=$(missions_hold)
check "held (hold ${held:-none})" [ -n "$held" ]
deploy FAKE_GATE_SECS=1 FAKE_DRAIN_MOVES_MAIN="$other"
check "failed (status $status)" [ "$status" -ne 0 ]
check "says main moved" grep -q "the missions main moved during the deploy" "$out"
check "main is where the landing left it" [ "$(main)" = "$other" ]
check "nothing is pending" [ ! -e "$live/deploy.pending" ]
check "nothing is left staged" bash -c '[ ! -e "$1/bin/spawn.staged" ] && [ ! -e "$1/web.staged" ]' _ "$live"
check "no spawn-hc binary is left staged" [ ! -e "$live/bin/spawn-hc.staged" ]
check "no node gateway binary is left staged" [ ! -e "$live/bin/spawn-node-gateway.staged" ]
check "stopped the integrator, then restarted the services" \
  bash -c 'grep -x -A99 -- "--user stop spawn-integrate" "$1" | grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve"' _ "$SYSTEMCTL_LOG"
check "released the owner's hold" [ -z "$(missions_hold)" ]
check "says so" grep -q "released the owner's hold $held on $missions" "$out"

echo "-- a pending deploy is completed after a plain stop, not a drain"
installed capable
# The deploy of HEAD died after its push; the verdict is still the one over
# the main it replaced, so this deploy stops once the pending one is complete.
git --git-dir="$missions" update-ref refs/heads/main "$head"
printf '%s %s\n' "$base" "$head" >"$live/deploy.pending"
rm -f "$SYSTEMCTL_LOG.drained"
deploy FAKE_STOP_DRAINS=1
check "refused after completing it (status $status)" [ "$status" -ne 0 ]
check "says the verdict is over the old main" grep -q "the verdict judged against $base, the missions main is $head" "$out"
check "never ran --drain" bash -c '! grep -q -- "--drain" "$1"' _ "$SPAWN_CALLS"
check "says it stops without a drain" grep -q "stopping the integrator without a drain" "$out"
check "held landings before that stop" \
  bash -c 'grep -A99 "held landings on" "$1" | grep -q "stopping the integrator without a drain"' _ "$out"
check "killed the integrator's main process before its stop, so the unit's drain never ran" \
  bash -c 'grep -x -A99 -- "--user kill --kill-whom=main --signal=SIGKILL spawn-integrate" "$1" | grep -qx -- "--user stop spawn-integrate"' _ "$SYSTEMCTL_LOG"
check "a stop that would drain never drained" [ ! -s "$SYSTEMCTL_LOG.drained" ]
check "released the deploy's hold" [ -z "$(missions_hold)" ]
check "completed the pending deploy" grep -q "completed the pending deploy: main $base -> $head" "$out"
check "deploy.pending is gone" [ ! -e "$live/deploy.pending" ]
check "the integrator was stopped, then started" \
  bash -c 'grep -x -A99 -- "--user stop spawn-integrate" "$1" | grep -qx -- "--user start spawn-integrate"' _ "$SYSTEMCTL_LOG"

echo "-- landings are held before the drain, and the stop after it never drains again"
installed capable
rm -f "$SYSTEMCTL_LOG.drained"
deploy FAKE_GATE_SECS=1 FAKE_STOP_DRAINS=1
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "held landings before the drain" \
  bash -c 'h=$(grep -n -m1 "^mission hold --source " "$1" | cut -d: -f1); d=$(grep -n -m1 -x -- "integrate --drain" "$1" | cut -d: -f1); [ -n "$h" ] && [ -n "$d" ] && [ "$h" -lt "$d" ]' _ "$SPAWN_CALLS"
check "said so" grep -q "held landings on $missions until the deploy ends" "$out"
check "killed the integrator's main process before its stop" \
  bash -c 'grep -x -A99 -- "--user kill --kill-whom=main --signal=SIGKILL spawn-integrate" "$1" | grep -qx -- "--user stop spawn-integrate"' _ "$SYSTEMCTL_LOG"
check "the drain's bound was the whole wait: the unit's stop never drained again" [ ! -s "$SYSTEMCTL_LOG.drained" ]
check "main moved to HEAD" [ "$(main)" = "$head" ]
check "released the deploy's hold" [ -z "$(missions_hold)" ]

echo "-- an owner's hold already active is the one kept"
installed capable
hold_missions
held=$(missions_hold)
check "held (hold ${held:-none})" [ -n "$held" ]
deploy FAKE_GATE_SECS=1
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "took no hold of its own (only deploy/hold.sh's)" [ "$(grep -c "^mission hold --source " "$SPAWN_CALLS")" -eq 1 ]
check "released the owner's hold" grep -q "released the owner's hold $held on $missions" "$out"

echo "-- an integrator that is not running"
installed capable
deploy FAKE_INTEGRATOR_INACTIVE=1
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "asked nothing to drain" bash -c '! grep -q -- "--drain" "$1"' _ "$SPAWN_CALLS"
check "main moved to HEAD" [ "$(main)" = "$head" ]

echo "-- a bad SPAWN_DEPLOY_DRAIN_SECS"
installed capable
hold_missions
held=$(missions_hold)
check "held (hold ${held:-none})" [ -n "$held" ]
backups_before=$(ls "$live/backups" | wc -l)
for bad in 0 abc 85801 86401 1.5 -3 999999999999999999999; do
  : >"$SYSTEMCTL_LOG"
  deploy SPAWN_DEPLOY_DRAIN_SECS="$bad"
  check "'$bad' refused (status $status)" [ "$status" -ne 0 ]
  check "'$bad': says why (R3 cap 85800)" grep -q "SPAWN_DEPLOY_DRAIN_SECS must be a whole number of seconds from 1 to 85800" "$out"
  check "'$bad': before touching a service" [ ! -s "$SYSTEMCTL_LOG" ]
done
check "says the owner's hold stays, and how to release it" \
  grep -q "an owner's hold on $missions stays held (deploy again, or: spawn mission release --source $missions)" "$out"
check "the owner's hold stays (hold $held)" [ "$(missions_hold)" = "$held" ]
spawn_live mission release --source "$missions" >/dev/null
check "before any backup" [ "$(ls "$live/backups" | wc -l)" -eq "$backups_before" ]
check "main did not move" [ "$(main)" = "$base" ]
# The cap's inclusive lower bound passes the early validation: drain=1 gets
# all the way to the disk guard (forced huge), so the refusal is the disk
# guard's, not the bound's. Runs after the seeded hold was released, so the
# exit trap's early hold inspection has nothing to release. The upper bound
# 85800 is exercised by the R2-C scenario below (it passes validation and is
# refused later by the hold need of exactly 86400).
deploy SPAWN_DEPLOY_DRAIN_SECS=1 SPAWN_DEPLOY_MIN_FREE_GB=1000000
check "drain=1 passes the bound check and dies at the disk guard (not the bound)" \
  bash -c 'grep -q "GB free, the deploy needs 1000000" "$1" && ! grep -q "from 1 to 85800" "$1"' _ "$out"

echo "== the mirror (SPAWN_DEPLOY_MIRROR)"
# The real binary again, without the drain's shim; no integrator to drain.
cp "$scratch/real-spawn" "$live/bin/spawn"
export FAKE_INTEGRATOR_INACTIVE=1
mirror=$scratch/mirror.git
git init -q --bare -b main "$mirror"
mirror_main() { git --git-dir="$mirror" rev-parse refs/heads/main; }
# mirror_at <commit>: the mirror's main is that commit, main is the base
# again with a verdict over it.
mirror_at() {
  git -C "$checkout" push -q -f "$mirror" "$1:refs/heads/main"
  git --git-dir="$missions" update-ref refs/heads/main "$base"
  verdict_over "$base"
  : >"$SYSTEMCTL_LOG"
}
# said_before <text> <text>: the deploy's output holds the first, on a line
# before the second.
said_before() {
  local first second
  first=$(grep -nF -- "$1" "$out" | head -n 1 | cut -d: -f1)
  second=$(grep -nF -- "$2" "$out" | head -n 1 | cut -d: -f1)
  [ -n "$first" ] && [ -n "$second" ] && [ "$first" -lt "$second" ]
}
# A git-remote-hang first in PATH: a mirror "hang::<any>" never answers.
printf '#!/bin/sh\nexec sleep 611\n' >"$scratch/fakebin/git-remote-hang"
chmod 755 "$scratch/fakebin/git-remote-hang"

echo "-- no mirror set"
mirror_at "$base"
deploy
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "main moved to HEAD" [ "$(main)" = "$head" ]
check "nothing was pushed to the mirror" [ "$(mirror_main)" = "$base" ]
check "nothing is said of a mirror" bash -c '! grep -qi mirror "$1"' _ "$out"

echo "-- a mirror behind the deployed main"
mirror_at "$base"
hold_missions
held=$(missions_hold)
check "held (hold ${held:-none})" [ -n "$held" ]
# An annotated tag on HEAD, and a configuration that pushes such tags along.
git --git-dir="$missions" -c user.name=test -c user.email=test@localhost tag -a -m "test-deploy" deployed-test "$head"
git --git-dir="$missions" config push.followTags true
deploy SPAWN_DEPLOY_MIRROR="$mirror"
git --git-dir="$missions" config --unset push.followTags
git --git-dir="$missions" tag -d deployed-test >/dev/null
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "the mirror's main is HEAD" [ "$(mirror_main)" = "$head" ]
check "the mirror got main alone: no tag, with push.followTags set" \
  [ "$(git --git-dir="$mirror" for-each-ref --format='%(refname)')" = refs/heads/main ]
check "says so" grep -q "published main $head to the mirror $mirror" "$out"
check "after the restart" said_before "restarted; live at $head" "published main $head"
check "and after the hold's release" said_before "released the owner's hold $held on $missions" "published main $head"

echo "-- a mirror that diverged (the mirror named in spawn.env)"
fork=$(git -C "$checkout" -c user.name=test -c user.email=test@localhost \
  commit-tree "$base^{tree}" -p "$base" -m "pushed to the mirror by hand")
mirror_at "$fork"
cp -p "$live/spawn.env" "$scratch/spawn.env.orig"
printf 'SPAWN_DEPLOY_MIRROR=%q\n' "$mirror" >>"$live/spawn.env"
deploy
check "the deploy still succeeded (status $status)" [ "$status" -eq 0 ]
check "main moved to HEAD" [ "$(main)" = "$head" ]
check "the services restarted" grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$SYSTEMCTL_LOG"
check "the mirror keeps its main" [ "$(mirror_main)" = "$fork" ]
check "says the mirror refused, naming both commits" \
  grep -q "the mirror $mirror refused main $head: its main is $fork, which $head does not contain; never forced" "$out"
check "in one line" [ "$(grep -c mirror "$out")" -eq 1 ]

echo "-- an empty SPAWN_DEPLOY_MIRROR in the environment, over spawn.env's"
mirror_at "$base"
deploy SPAWN_DEPLOY_MIRROR=
check "succeeded (status $status)" [ "$status" -eq 0 ]
check "nothing was pushed to the mirror" [ "$(mirror_main)" = "$base" ]
check "nothing is said of a mirror" bash -c '! grep -qi mirror "$1"' _ "$out"
cp -p "$scratch/spawn.env.orig" "$live/spawn.env"

echo "-- a mirror that is not there"
mirror_at "$base"
deploy SPAWN_DEPLOY_MIRROR="$scratch/no-such-mirror.git"
check "the deploy still succeeded (status $status)" [ "$status" -eq 0 ]
check "main moved to HEAD" [ "$(main)" = "$head" ]
check "says it could not publish" \
  grep -q "could not publish main $head to the mirror $scratch/no-such-mirror.git (git push exit " "$out"
check "in one line" [ "$(grep -c mirror "$out")" -eq 1 ]

echo "-- a mirror that never answers"
mirror_at "$base"
start=$(date +%s)
deploy SPAWN_DEPLOY_MIRROR=hang::mirror SPAWN_DEPLOY_MIRROR_SECS=3
check "the deploy still succeeded (status $status)" [ "$status" -eq 0 ]
check "main moved to HEAD" [ "$(main)" = "$head" ]
check "says the bound was reached" \
  grep -q "the mirror hang::mirror did not take main $head within 3 s (SPAWN_DEPLOY_MIRROR_SECS)" "$out"
check "in one line" [ "$(grep -c mirror "$out")" -eq 1 ]
check "waited the bound, not the mirror's 611 s ($(($(date +%s) - start)) s in all)" [ $(($(date +%s) - start)) -lt 300 ]
check "the push is not left running" bash -c '! pgrep -u "$(id -u)" -fx "sleep 611" >/dev/null'

echo "-- a deploy that failed, with main moved"
mirror_at "$base"
deploy SPAWN_DEPLOY_MIRROR="$mirror" DEPLOY_TEST_AFTER_PUSH=fail
check "failed (status $status)" [ "$status" -ne 0 ]
check "main moved to HEAD" [ "$(main)" = "$head" ]
check "nothing was pushed to the mirror" [ "$(mirror_main)" = "$base" ]
check "nothing is said of a mirror" bash -c '! grep -qi mirror "$1"' _ "$out"

echo "-- a bad SPAWN_DEPLOY_MIRROR_SECS"
mirror_at "$base"
for bad in 0 61 abc; do
  deploy SPAWN_DEPLOY_MIRROR="$mirror" SPAWN_DEPLOY_MIRROR_SECS="$bad"
  check "'$bad' refused (status $status)" [ "$status" -ne 0 ]
  check "'$bad': says why" grep -q "SPAWN_DEPLOY_MIRROR_SECS must be a whole number of seconds from 1 to 60" "$out"
  check "'$bad': before touching a service" [ ! -s "$SYSTEMCTL_LOG" ]
done
check "main did not move" [ "$(main)" = "$base" ]
check "nothing was pushed to the mirror" [ "$(mirror_main)" = "$base" ]

echo "-- a mirror that carries a credential"
mirror_at "$base"
export GIT_ARGV_LOG=$scratch/git-argv.log
secret=FAKEs3cretT0ken
git --git-dir="$missions" remote add leaky "https://$secret@127.0.0.1:1/x.git"
git --git-dir="$missions" remote add leaky-push "$mirror"
git --git-dir="$missions" config remote.leaky-push.pushurl "ssh://deploy:$secret@127.0.0.1:1/x.git"
backups_before=$(ls "$live/backups" | wc -l)
# <what>|<SPAWN_DEPLOY_MIRROR>|<the refusal's words>[|<a git configuration, key=value>]
for refused in "a password in an https URL|https://user:$secret@127.0.0.1:1/x.git|SPAWN_DEPLOY_MIRROR is a URL that carries a credential" \
  "a token as the user of an HTTPS URL|HTTPS://$secret@127.0.0.1:1/x.git|SPAWN_DEPLOY_MIRROR is a URL that carries a credential" \
  "a password in an ssh URL|ssh://git:$secret@127.0.0.1:1/x.git|SPAWN_DEPLOY_MIRROR is a URL that carries a credential" \
  "a password behind a transport prefix|hang::https://user:$secret@127.0.0.1:1/x.git|SPAWN_DEPLOY_MIRROR is a URL that carries a credential" \
  "a remote whose URL carries a token|leaky|the mirror leaky (SPAWN_DEPLOY_MIRROR) is pushed to a URL that carries a credential" \
  "a remote whose pushurl carries a password|leaky-push|the mirror leaky-push (SPAWN_DEPLOY_MIRROR) is pushed to a URL that carries a credential" \
  "a URL that url.*.insteadOf rewrites to one with a token|https://127.0.0.1:1/x.git|the mirror https://127.0.0.1:1/x.git (SPAWN_DEPLOY_MIRROR) is pushed to a URL that carries a credential|url.https://$secret@127.0.0.1:1/.insteadOf=https://127.0.0.1:1/"; do
  IFS='|' read -r what value words config <<<"$refused"
  [ -z "$config" ] || git --git-dir="$missions" config "${config%%=*}" "${config#*=}"
  : >"$SYSTEMCTL_LOG"
  : >"$GIT_ARGV_LOG"
  deploy SPAWN_DEPLOY_MIRROR="$value"
  [ -z "$config" ] || git --git-dir="$missions" config --unset "${config%%=*}"
  check "$what: refused (status $status)" [ "$status" -ne 0 ]
  check "$what: says why, and where the credential goes" \
    bash -c 'grep -F -- "$2" "$1" | grep -q "credential helper (gh auth setup-git) or use a deploy key over ssh"' _ "$out" "$words"
  check "$what: the credential is not in the output" bash -c '! grep -qF -- "$2" "$1"' _ "$out" "$secret"
  check "$what: nor on any git command line (of $(wc -l <"$GIT_ARGV_LOG"))" \
    bash -c '[ -s "$1" ] && ! grep -qF -- "$2" "$1"' _ "$GIT_ARGV_LOG" "$secret"
  check "$what: no push ran" bash -c '! grep -q "^push \| push " "$1"' _ "$GIT_ARGV_LOG"
  check "$what: before touching a service" [ ! -s "$SYSTEMCTL_LOG" ]
done
unset GIT_ARGV_LOG
git --git-dir="$missions" remote remove leaky
git --git-dir="$missions" remote remove leaky-push
check "before any backup" [ "$(ls "$live/backups" | wc -l)" -eq "$backups_before" ]
check "main did not move" [ "$(main)" = "$base" ]
check "nothing was pushed to the mirror" [ "$(mirror_main)" = "$base" ]

echo
echo "== R2: hold ownership state machine and the PID-stamped gate mode (PR#333 Round 2)"
# This section runs after the mirror suite, which left FAKE_INTEGRATOR_INACTIVE=1
# exported and the real installed binary at $live/bin/spawn (restored from
# $scratch/real-spawn). Every R2 deploy states its integrator environment
# explicitly. The scenarios drive the substituted TEST_DEPLOY_SCRIPT (the
# edited deploy/deploy.sh) against the same fake systemctl/git and the
# ephemeral PG.
r2=$scratch/r2
mkdir -p "$r2"
cp "$scratch/real-spawn" "$r2/real-spawn"
# r2_shim <calls-log> <ttl-log>: an observing spawn at $live/bin/spawn that
# logs every argv, records the SPAWN_SOURCE_HOLD_SECS handed to `mission
# hold`, scripts `integrate --drain` (sleep FAKE_GATE_SECS, exit 0) and
# delegates every other call to the real binary. Its marker comments carry
# the same usage/units/CAS text as the R3 binary, so the binary probes
# answer "units-capable" and "hold-CAS-capable"; the PID-stamped mode file
# is the decisive input under test, and the CAS argv is forwarded to the
# real R3 binary + ephemeral PG.
r2_shim() {
  local calls=$1 ttl=$2
  cat >"$live/bin/spawn" <<EOF
#!/bin/sh
# R2/R3 observing shim; probe markers (same text as the R3 binary):
# usage: spawn integrate [--once | --drain] [--root <dir>]
# integrate: gates run in systemd user units (spawn-gate-*): a restart does not stop them
# spawn mission hold --source <path> [--reason <text>] [--if-unheld | --expect-hold <id>]
# spawn mission release --source <path> [--expect-hold <id>]
printf '%s\n' "\$*" >>"$calls"
if [ "\${1-}" = mission ] && [ "\${2-}" = hold ]; then
  printf '%s\n' "\${SPAWN_SOURCE_HOLD_SECS-}" >>"$ttl"
fi
if [ "\${1-} \${2-}" = "integrate --drain" ]; then
  sleep "\${FAKE_GATE_SECS:-1}"
  exit 0
fi
exec "$r2/real-spawn" "\$@"
EOF
  chmod 755 "$live/bin/spawn"
  : >"$calls"
  : >"$ttl"
}
# r2_mode_fixture <dir> <pid> <children|units>: the NUL gate-env record the
# warm-up waits for (pid first) and the exact "<pid> <mode>" .mode record.
r2_mode_fixture() {
  local dir=$1 pid=$2 mode=$3
  mkdir -p "$dir"
  printf 'SPAWN_INTEGRATE_PID=%s\0HOME=%s\0PATH=%s\0' "$pid" "$fake_home" "$PATH" >"$dir/gate-env"
  printf '%s %s\n' "$pid" "$mode" >"$dir/gate-env.mode"
}
# r2_seed_manual_hold <ttl-secs> <reason>: a manual operator hold (a reason
# that does not start with "owner gate ") through the real installed binary.
r2_seed_manual_hold() {
  local ttl=$1 reason=$2
  ( set -a; . "$live/spawn.env"; set +a
    SPAWN_SOURCE_HOLD_SECS="$ttl" "$live/bin/spawn" mission hold \
      --source "$missions" --reason "$reason" ) >/dev/null
}
r2_hold_reason() {
  spawn_live mission list |
    jq -r --arg s "$missions" '[.holds[]? | select(.source == $s)] | first | .reason // ""'
}
# The no-op systemd-run fake first in PATH so a successful deploy's
# warm_base_cache detaches its unit without touching the host user manager.
r2_warm_path="$scratch/fakebin-warm:$scratch/fakebin:$PATH"

echo "-- R2-A: a manual operator hold is preserved across a successful deploy"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
: >"$SYSTEMCTL_LOG"
a_reason="manual operator hold R2-A $(date +%s)"
r2_seed_manual_hold 86400 "$a_reason"
a_held=$(missions_hold)
check "R2-A: manual hold seeded (hold ${a_held:-none})" [ -n "$a_held" ]
deploy FAKE_INTEGRATOR_INACTIVE=1
check "R2-A: deploy succeeded (status $status)" [ "$status" -eq 0 ]
check "R2-A: the manual hold survived" [ "$(missions_hold)" = "$a_held" ]
check "R2-A: its reason is unchanged" [ "$(r2_hold_reason)" = "$a_reason" ]
check "R2-A: deploy says it leaves the manual hold" \
  grep -qF "leaving the pre-existing manual hold $a_held on $missions (reason: $a_reason; " "$out"
check "R2-A: deploy never releases the manual hold" \
  bash -c '! grep -q "released the owner.s hold" "$1"' _ "$out"
check "R2-A: the integrator unit was stopped" grep -qx -- "--user stop spawn-integrate" "$SYSTEMCTL_LOG"
check "R2-A: main moved to HEAD" [ "$(main)" = "$head" ]
spawn_live mission release --source "$missions" >/dev/null

echo "-- R2-B: a manual operator hold is preserved across a failed deploy"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
: >"$SYSTEMCTL_LOG"
b_reason="manual operator hold R2-B $(date +%s)"
r2_seed_manual_hold 86400 "$b_reason"
b_held=$(missions_hold)
check "R2-B: manual hold seeded (hold ${b_held:-none})" [ -n "$b_held" ]
deploy FAKE_INTEGRATOR_INACTIVE=1 DEPLOY_TEST_AFTER_PUSH=fail
check "R2-B: deploy failed after its push (status $status)" [ "$status" -ne 0 ]
check "R2-B: the manual hold survived the failure" [ "$(missions_hold)" = "$b_held" ]
check "R2-B: its reason is unchanged" [ "$(r2_hold_reason)" = "$b_reason" ]
check "R2-B: deploy says it leaves the manual hold" \
  grep -qF "leaving the pre-existing manual hold $b_held on $missions (reason: $b_reason; " "$out"
check "R2-B: the failure path restarted the services" \
  grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$SYSTEMCTL_LOG"
check "R2-B: main moved to HEAD by the landed push" [ "$(main)" = "$head" ]
spawn_live mission release --source "$missions" >/dev/null
git --git-dir="$missions" update-ref refs/heads/main "$base"

echo "-- R2-C: an expiring manual hold too short for the drain need is refused before the stop"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
r2_mode_fixture "$r2/c" 4242 children
: >"$SYSTEMCTL_LOG"
c_reason="manual operator hold R2-C expiring"
r2_seed_manual_hold 3600 "$c_reason"
c_held=$(missions_hold)
check "R2-C: expiring manual hold seeded (hold ${c_held:-none})" [ -n "$c_held" ]
deploy FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r2/c/gate-env" SPAWN_DEPLOY_DRAIN_SECS=85800
check "R2-C: deploy refused (status $status)" [ "$status" -ne 0 ]
check "R2-C: stable refusal phrase names the deploy and source" \
  grep -qF "refusing to stop the integrator for a deploy on $missions" "$out"
check "R2-C: names the active hold as a manual operator hold" \
  grep -qF "is a manual operator hold (reason: $c_reason)" "$out"
check "R2-C: 85800 drain + 600 margin is exactly the capped need 86400, and the TTL bound matches" \
  bash -c 'grep -qF "the deploy needs 86400s" "$1" && grep -qF "SPAWN_SOURCE_HOLD_SECS at least 86400" "$1"' _ "$out"
check "R2-C: no stop or kill reached the integrator" \
  bash -c '! grep -E "^--user (stop|kill) .*spawn-integrate" "$1"' _ "$SYSTEMCTL_LOG"
check "R2-C: the manual hold survived" [ "$(missions_hold)" = "$c_held" ]
check "R2-C: its reason is unchanged" [ "$(r2_hold_reason)" = "$c_reason" ]
check "R2-C: main did not move" [ "$(main)" = "$base" ]
spawn_live mission release --source "$missions" >/dev/null

echo "-- R2-D: a long drain enlarges the hold TTL and renews the expiring owner-gate hold"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
hold_missions
d_held=$(missions_hold)
check "R2-D: owner-gate hold seeded by deploy/hold.sh (hold ${d_held:-none})" [ -n "$d_held" ]
r2_shim "$r2/d-calls.log" "$r2/d-ttl.log"
r2_mode_fixture "$r2/d" 4242 children
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r2/d/gate-env" SPAWN_DEPLOY_DRAIN_SECS=14400 \
  FAKE_GATE_SECS=1 FAKE_SYSTEMD_RUN_LOG="$r2/d-warm.args"
check "R2-D: deploy succeeded (status $status)" [ "$status" -eq 0 ]
check "R2-D: the renewal carried exactly the enlarged TTL 15000 (one hold call)" \
  bash -c '[ "$(wc -l <"$1")" -eq 1 ] && grep -qx 15000 "$1"' _ "$r2/d-ttl.log"
check "R2-D: says it renewed the owner-gate hold for 15000s" \
  grep -qF "renewed the owner-gate hold $d_held on $missions for 15000s" "$out"
check "R2-D: the children mode forced exactly one --drain" \
  [ "$(grep -cx -- "integrate --drain" "$r2/d-calls.log")" -eq 1 ]
check "R2-D: says it is draining" grep -q "draining spawn-integrate" "$out"
check "R2-D: the owner-gate hold was released at exit" [ -z "$(missions_hold)" ]
check "R2-D: says it released the owner's hold" grep -qF "released the owner's hold" "$out"
check "R2-D: main moved to HEAD" [ "$(main)" = "$head" ]

echo "-- R2-E: the PID-stamped mode file decides drain vs units over the binary marker"
# E-child: a marker-rich shim (claims units support) but the mode record says
# "<pid> children": the deploy must drain exactly once.
r2_mode_fixture "$r2/e-child" 4242 children
r2_shim "$r2/e-child-calls.log" "$r2/e-child-ttl.log"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r2/e-child/gate-env" FAKE_GATE_SECS=1 \
  FAKE_SYSTEMD_RUN_LOG="$r2/e-child-warm.args"
check "R2-E child: deploy succeeded (status $status)" [ "$status" -eq 0 ]
check "R2-E child: a 4242 children mode forces exactly one --drain despite the units marker" \
  [ "$(grep -cx -- "integrate --drain" "$r2/e-child-calls.log")" -eq 1 ]
check "R2-E child: says it drains" grep -q "draining spawn-integrate" "$out"
check "R2-E child: the shim's clean drain is reported" \
  grep -q "drained: every gate that was running recorded its verdict" "$out"
check "R2-E child: stopped the integrator" grep -qx -- "--user stop spawn-integrate" "$SYSTEMCTL_LOG"
# E-unit: the exact "<pid> units" record takes the unit branch: no drain.
r2_mode_fixture "$r2/e-unit" 4242 units
r2_shim "$r2/e-unit-calls.log" "$r2/e-unit-ttl.log"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r2/e-unit/gate-env" FAKE_GATE_SECS=1 \
  FAKE_SYSTEMD_RUN_LOG="$r2/e-unit-warm.args"
check "R2-E unit: deploy succeeded (status $status)" [ "$status" -eq 0 ]
check "R2-E unit: a 4242 units mode never runs --drain" \
  bash -c '! grep -q -- "--drain" "$1"' _ "$r2/e-unit-calls.log"
check "R2-E unit: says the gates run in their own units and keep running" \
  grep -q "its gates run in systemd units of their own and keep running" "$out"
check "R2-E unit: never says it drains" bash -c '! grep -q "draining spawn-integrate" "$1"' _ "$out"
check "R2-E unit: stopped the integrator" grep -qx -- "--user stop spawn-integrate" "$SYSTEMCTL_LOG"

echo "-- R3-F: Case 1 acquires atomically with --if-unheld and the exit releases the exact id"
r3=$scratch/r3
mkdir -p "$r3"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r2_mode_fixture "$r3/f-child" 4242 children
r2_shim "$r3/f-calls.log" "$r3/f-ttl.log"
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r3/f-child/gate-env" SPAWN_DEPLOY_DRAIN_SECS=1 \
  FAKE_GATE_SECS=0 FAKE_SYSTEMD_RUN_LOG="$r3/f-warm.args"
check "R3-F: deploy succeeded (status $status)" [ "$status" -eq 0 ]
check "R3-F: Case 1 hold argv carries --if-unheld after the canonical reason" \
  grep -Fqx "mission hold --source $missions --reason deploy: no landing while the integrator drains and stops --if-unheld" "$r3/f-calls.log"
f_hold=$(sed -n 's/.*(hold \([0-9][0-9]*\), TTL.*/\1/p' "$out" | head -n1)
check "R3-F: the output names the acquired hold (hold ${f_hold:-none})" [ -n "$f_hold" ]
# The exit trap runs AFTER install_build has replaced the observing shim with
# the staged binary, so the exact-id CAS release is observed through its
# result line (the CAS response echoes the released id) and the empty hold
# list; the argv-level --expect-hold contract is pinned by the Rust PG tests
# and the standalone fast harness's post-install call log.
check "R3-F: the exit trap reported releasing the exact acquired id" \
  grep -Fq "released the owner's hold $f_hold on $missions" "$out"
check "R3-F: no replacement-skip was reported on release" \
  bash -c '! grep -q "was replaced by a newer hold" "$1"' _ "$out"
check "R3-F: the CAS release removed the hold" [ -z "$(missions_hold)" ]
check "R3-F: the children fixture forced exactly one --drain" \
  [ "$(grep -cx -- "integrate --drain" "$r3/f-calls.log")" -eq 1 ]
check "R3-F: the hold line records the single drain mode decision" grep -q "stop mode drain" "$out"
check "R3-F: stopped the integrator" grep -qx -- "--user stop spawn-integrate" "$SYSTEMCTL_LOG"
check "R3-F: main moved to HEAD" [ "$(main)" = "$head" ]

echo "-- R3-G: an owner-gate hold is CAS-renewed to a new id and released by that exact id"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
hold_missions
g_held=$(missions_hold)
g_reason=$(r2_hold_reason)
check "R3-G: owner-gate hold seeded (hold ${g_held:-none})" [ -n "$g_held" ]
check "R3-G: the seeded reason is the owner-gate reason" \
  bash -c '[[ "$1" == "owner gate "* ]]' _ "$g_reason"
r2_shim "$r3/g-calls.log" "$r3/g-ttl.log"
r2_mode_fixture "$r3/g-child" 4242 children
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r3/g-child/gate-env" SPAWN_DEPLOY_DRAIN_SECS=14400 \
  FAKE_GATE_SECS=1 FAKE_SYSTEMD_RUN_LOG="$r3/g-warm.args"
check "R3-G: deploy succeeded (status $status)" [ "$status" -eq 0 ]
check "R3-G: the renewal carried exactly the enlarged TTL 15000 (one hold call)" \
  bash -c '[ "$(wc -l <"$1")" -eq 1 ] && grep -qx 15000 "$1"' _ "$r3/g-ttl.log"
check "R3-G: the renewal argv uses --expect-hold with the seeded id" \
  grep -Fq "mission hold --source $missions --reason $g_reason --expect-hold $g_held" "$r3/g-calls.log"
g_new=$(grep -oE "renewed the owner-gate hold $g_held on $missions for 15000s as hold [0-9]+" "$out" |
  sed -E 's/.* as hold ([0-9]+)$/\1/' | head -n1)
check "R3-G: the renewal output names a new hold id (old $g_held -> new ${g_new:-none})" \
  bash -c '[ -n "$1" ] && [ "$1" != "$2" ]' _ "$g_new" "$g_held"
# As in R3-F, the exit release happens through the installed staged binary
# (the shim is replaced at install_build); its exact renewed id is proven by
# the release result line plus the empty hold list.
check "R3-G: the exit trap reported releasing the renewed exact id" \
  grep -Fq "released the owner's hold $g_new on $missions" "$out"
check "R3-G: no replacement-skip was reported on release" \
  bash -c '! grep -q "was replaced by a newer hold" "$1"' _ "$out"
check "R3-G: the renewed hold was released" [ -z "$(missions_hold)" ]
check "R3-G: exactly one --drain" \
  [ "$(grep -cx -- "integrate --drain" "$r3/g-calls.log")" -eq 1 ]
check "R3-G: main moved to HEAD" [ "$(main)" = "$head" ]

echo "-- R3-H: a MainPID/marker change between the decision and the stop refuses before any stop"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r2_mode_fixture "$r3/h-unit" 4242 units
r2_shim "$r3/h-calls.log" "$r3/h-ttl.log"
rm -f "$r3/h-seq.state"
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  FAKE_MAINPID_SEQ="4242 4243" FAKE_MAINPID_SEQ_STATE="$r3/h-seq.state" \
  SPAWN_GATE_ENV_FILE="$r3/h-unit/gate-env" FAKE_SYSTEMD_RUN_LOG="$r3/h-warm.args"
check "R3-H: the mode flip refuses the deploy (status $status)" [ "$status" -ne 0 ]
check "R3-H: names the mode-change refusal" \
  grep -q "the integrator's gate mode changed between the hold decision and the stop" "$out"
check "R3-H: exactly two MainPID reads happened (decision + re-verify)" \
  [ "$(cat "$r3/h-seq.state" 2>/dev/null || echo 0)" = "2" ]
check "R3-H: no stop or kill reached the integrator" \
  bash -c '! grep -E "^--user (stop|kill) .*spawn-integrate" "$1"' _ "$SYSTEMCTL_LOG"
check "R3-H: no drain was run" bash -c '! grep -q -- "--drain" "$1"' _ "$r3/h-calls.log"
h_hold=$(sed -n 's/.*(hold \([0-9][0-9]*\), TTL.*/\1/p' "$out" | head -n1)
check "R3-H: the decision-time hold was acquired (hold ${h_hold:-none})" [ -n "$h_hold" ]
check "R3-H: the exit trap released the acquired hold by its exact id" \
  grep -Fqx "mission release --source $missions --expect-hold $h_hold" "$r3/h-calls.log"
check "R3-H: the hold is gone" [ -z "$(missions_hold)" ]
check "R3-H: main did not move" [ "$(main)" = "$base" ]

echo "== R2 hold/mode scenarios done =="

# ===========================================================================
# R5 heavy behavioral section (only reached in the full PG + web suite).
# The always-run R5 static block above pins the exact text/order; these
# scenarios drive the edited deploy.sh against the same fake systemctl/git
# and the ephemeral database. The dedicated fast harness
# (/data01/t3-evidence/pr333-r5-author/scripts/fast-harness-r5.sh) runs the
# same contracts with cargo/bwrap seams in seconds.
# ===========================================================================
echo "== R5: Round 5 CR fixes (units plain-stop + drain+600, drift/inactive refusal, pending CAS staging) =="
r5=$scratch/r5
mkdir -p "$r5"
# r5_snapshot <tag>: keep copies of the shared output/logs for post-mortem.
r5_snapshot() {
  cp "$out" "$r5/$1.out" 2>/dev/null || true
  cp "$SYSTEMCTL_LOG" "$r5/$1.systemctl.log" 2>/dev/null || true
}

# ---------------------------------------------------------------------------
# r5-heavy-units-stop-only: a strict "<pid> units" record with
# SPAWN_DEPLOY_DRAIN_SECS=30. Under R6-2 the units need is the effective
# window (max(deploy drain 30, integrator own window 7260 from the 7200
# default, empty TimeoutStopUSec -> 7260) = 7260) + 600 = 7860s; the deploy
# stops the integrator with exactly ONE plain `systemctl --user stop` — never
# the SIGKILL-first stop_unit_now path.
# ---------------------------------------------------------------------------
echo "-- r5-heavy-units-stop-only: units mode = one plain stop under the 7860s R6 need"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r5_u_dir=$r5/u-unit
r2_mode_fixture "$r5_u_dir" 4242 units
installed units
: >"$SYSTEMCTL_LOG"
r5_u_calls=$SPAWN_CALLS
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r5_u_dir/gate-env" SPAWN_DEPLOY_DRAIN_SECS=30 \
  FAKE_SYSTEMD_RUN_LOG="$r5/u-warm.args"
r5_snapshot u-stop
check "R5 units: deploy succeeded (status $status)" [ "$status" -eq 0 ]
check "R6 units: pins the 7860s need (effective 7260 + 600) and stop mode units" \
  grep -qF "covers the 7860s need; stop mode units" "$out"
check "R6 units: the TimeoutStopUSec show was queried for the sizing" \
  bash -c '[ "$(grep -cx -- "--user show -p TimeoutStopUSec --value spawn-integrate" "$1")" -ge 1 ]' _ "$SYSTEMCTL_LOG"
check "R5 units: says the gates survive and the next integrator adopts them" \
  grep -qF "its gates run in systemd units of their own and keep running; the integrator that starts next adopts them" "$out"
check "R5 units: pins the strict marker MainPID 4242" \
  grep -qF "strict marker match, MainPID 4242" "$out"
check "R5 units: exactly one plain --user stop spawn-integrate argv line" \
  bash -c '[ "$(grep -cx -- "--user stop spawn-integrate" "$1")" -eq 1 ]' _ "$SYSTEMCTL_LOG"
check "R5 units: ZERO SIGKILL-by-main kills of spawn-integrate" \
  bash -c '[ "$(grep -Fxc -- "--user kill --kill-whom=main --signal=SIGKILL spawn-integrate" "$1")" -eq 0 ]' _ "$SYSTEMCTL_LOG"
check "R5 units: no kill argv of any kind targets spawn-integrate" \
  bash -c '! grep -E "^--user kill .*spawn-integrate" "$1"' _ "$SYSTEMCTL_LOG"
check "R5 units: never asked the integrator to --drain" \
  bash -c '! grep -cx -- "integrate --drain" "$1"' _ "$r5_u_calls"
check "R5 units: the strict MainPID reader ran at least twice (decision + re-verify)" \
  bash -c '[ "$(grep -cx -- "--user show -p MainPID --value spawn-integrate" "$1")" -ge 2 ]' _ "$SYSTEMCTL_LOG"
check "R5 units: main moved to HEAD" [ "$(main)" = "$head" ]
check "R5 units: the deploy hold was released" [ -z "$(missions_hold)" ]
check "R5 units: on_exit removed the four staged artifacts" \
  bash -c 'for p in spawn.staged spawn-hc.staged spawn-node-gateway.staged; do [ ! -e "$1/bin/$p" ] || exit 1; done; [ ! -e "$1/web.staged" ]' _ "$live"

# ---------------------------------------------------------------------------
# r5-heavy-units-drift: the MainPID sequence flips 4242 -> 4243 between the
# decision read and the stop re-verify. The R5 branch refuses with the
# R3-H substring BEFORE any stop/kill; the exit trap still releases the
# exact decision-time hold id.
# ---------------------------------------------------------------------------
echo "-- r5-heavy-units-drift: MainPID flip at the stop re-verify refuses untouched"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r5_d_dir=$r5/drift
r2_mode_fixture "$r5_d_dir" 4242 units
r5_d_calls=$r5/d-calls.log
r2_shim "$r5_d_calls" "$r5/d-ttl.log"
rm -f "$r5/d-seq.state"
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  FAKE_MAINPID_SEQ="4242 4243" FAKE_MAINPID_SEQ_STATE="$r5/d-seq.state" \
  SPAWN_GATE_ENV_FILE="$r5_d_dir/gate-env" FAKE_SYSTEMD_RUN_LOG="$r5/d-warm.args"
r5_snapshot d-drift
check "R5 drift: deploy refused (status $status)" [ "$status" -ne 0 ]
check "R5 drift: names the mode-change refusal" \
  grep -qF "the integrator's gate mode changed between the hold decision and the stop" "$out"
check "R5 drift: die records the recorded pid and the strict-read placeholder" \
  grep -qF "recorded MainPID 4242 units; now <no strict units record:" "$out"
check "R5 drift: exactly two MainPID reads happened (decision + re-verify)" \
  [ "$(cat "$r5/d-seq.state" 2>/dev/null || echo 0)" = "2" ]
check "R5 drift: no stop or kill reached the integrator" \
  bash -c '! grep -E "^--user (stop|kill) .*spawn-integrate" "$1"' _ "$SYSTEMCTL_LOG"
check "R5 drift: no drain was run" bash -c '! grep -q -- "--drain" "$1"' _ "$r5_d_calls"
r5_d_hold=$(sed -n 's/.*(hold \([0-9][0-9]*\), TTL.*/\1/p' "$out" | head -n1)
check "R5 drift: the decision-time hold was acquired (hold ${r5_d_hold:-none})" [ -n "$r5_d_hold" ]
check "R5 drift: the exit trap released the acquired hold by its exact id" \
  grep -Fqx "mission release --source $missions --expect-hold $r5_d_hold" "$r5_d_calls"
check "R5 drift: the hold is gone" [ -z "$(missions_hold)" ]
check "R5 drift: main did not move" [ "$(main)" = "$base" ]

# ---------------------------------------------------------------------------
# r5-heavy-units-inactive: the decision-time is-active says active (rc 0)
# but the stop re-verify says inactive (rc 3). Same refusal contract with
# the explicit inactive wording; no stop/kill is issued.
# ---------------------------------------------------------------------------
echo "-- r5-heavy-units-inactive: the stop re-verify finds the unit inactive"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r5_i_dir=$r5/inactive
r2_mode_fixture "$r5_i_dir" 4242 units
r5_i_calls=$r5/i-calls.log
r2_shim "$r5_i_calls" "$r5/i-ttl.log"
rm -f "$r5/i-active.state"
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  FAKE_ACTIVE_SEQ="0 3" FAKE_ACTIVE_SEQ_STATE="$r5/i-active.state" \
  SPAWN_GATE_ENV_FILE="$r5_i_dir/gate-env" FAKE_SYSTEMD_RUN_LOG="$r5/i-warm.args"
r5_snapshot i-inactive
check "R5 inactive: deploy refused (status $status)" [ "$status" -ne 0 ]
check "R5 inactive: names the mode-change refusal" \
  grep -qF "the integrator's gate mode changed between the hold decision and the stop" "$out"
check "R5 inactive: covers the inactive/drift wording" \
  grep -qF "the unit may be inactive or its MainPID/marker drifted" "$out"
check "R5 inactive: exactly two is-active reads happened (decision + re-verify)" \
  [ "$(cat "$r5/i-active.state" 2>/dev/null || echo 0)" = "2" ]
check "R5 inactive: no stop or kill reached the integrator" \
  bash -c '! grep -E "^--user (stop|kill) .*spawn-integrate" "$1"' _ "$SYSTEMCTL_LOG"
r5_i_hold=$(sed -n 's/.*(hold \([0-9][0-9]*\), TTL.*/\1/p' "$out" | head -n1)
check "R5 inactive: the decision-time hold was acquired (hold ${r5_i_hold:-none})" [ -n "$r5_i_hold" ]
check "R5 inactive: the exit trap released the acquired hold by its exact id" \
  grep -Fqx "mission release --source $missions --expect-hold $r5_i_hold" "$r5_i_calls"
check "R5 inactive: the hold is gone" [ -z "$(missions_hold)" ]
check "R5 inactive: main did not move" [ "$(main)" = "$base" ]

# ---------------------------------------------------------------------------
# r5-heavy-pending-stage: a synthetic deploy.pending from an interrupted
# first rollout (<base> <head>, main still at <base>) plus a marker-free
# live `old` shim and no spawn.staged makes the pending block call
# stage_pending_cas_binary. A fake cargo seam (first on PATH for this
# deploy only) answers fetch/build and emits a CAS-marker observing spawn
# that delegates to the real built binary, so the pending `now` hold and
# the exit release run against the ephemeral database for real.
# ---------------------------------------------------------------------------
echo "-- r5-heavy-pending-stage: R5-3 stages the pending head CAS binary before hold_landings now"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r5_pf=$r5/pending-fakebin
r5_pt=$r5/pending-target
mkdir -p "$r5_pf" "$r5_pt"
rm -f "$live/bin/spawn.staged" "$r5/pending-cargo.log" "$r5/pending-calls.log"
installed old
: >"$SPAWN_CALLS"
: >"$SYSTEMCTL_LOG"
printf '%s %s\n' "$base" "$head" >"$pending"
cat >"$r5_pf/cargo" <<R5_CARGO_EOF
#!/bin/sh
echo "cargo \$*" >>"$r5/pending-cargo.log"
case "\${1-}" in
  fetch) exit 0 ;;
  build)
    out=\${CARGO_TARGET_DIR:-$r5_pt}
    mkdir -p "\$out/release"
    cat >"\$out/release/spawn" <<'R5_STAGED_EOF'
#!/bin/sh
# CAS probe markers (R5 pending seam):
# spawn mission hold --source <path> [--reason <text>] [--if-unheld | --expect-hold <id>]
# spawn mission release --source <path> [--expect-hold <id>]
echo "\$*" >>"$r5/pending-calls.log"
exec "$scratch/real-spawn" "\$@"
R5_STAGED_EOF
    chmod 0755 "\$out/release/spawn"
    exit 0 ;;
esac
exit 0
R5_CARGO_EOF
chmod 755 "$r5_pf/cargo"
deploy PATH="$r5_pf:$r2_warm_path" SPAWN_DEPLOY_TARGET="$r5_pt" \
  FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r5/pending-gate-env" FAKE_SYSTEMD_RUN_LOG="$r5/pending-warm.args"
r5_snapshot p-stage
check "R5 pending: deploy succeeded (status $status)" [ "$status" -eq 0 ]
check "R6 pending: helper announced staging the checked-out HEAD ($head) for the pending name" \
  grep -qF "staging a CAS-capable spawn binary from the checked-out HEAD $head (" "$out"
check "R6 pending: the announcement still names the pending record head" \
  grep -qF "to complete the pending deploy named $head" "$out"
check "R5 pending: helper announced the staged binary path" \
  grep -qF "pending CAS binary staged at $live/bin/spawn.staged" "$out"
check "R5 pending: fake cargo recorded the locked fetch" \
  grep -qF "cargo fetch --locked -q" "$r5/pending-cargo.log"
check "R5 pending: fake cargo recorded the release build" \
  grep -qF "cargo build --release -q" "$r5/pending-cargo.log"
check "R5 pending: spawn.staged exists, is executable and carries both CAS markers" \
  bash -c '[ -x "$1" ] && grep -aqF -- "--expect-hold" "$1" && grep -aqF -- "--if-unheld" "$1"' _ "$live/bin/spawn.staged"
check "R5 pending: the pending record was completed and removed" [ ! -e "$pending" ]
r5_p_hold=$(sed -n 's/.*(hold \([0-9][0-9]*\), TTL.*/\1/p' "$out" | head -n1)
check "R5 pending: the now-path acquired a hold (hold ${r5_p_hold:-none})" [ -n "$r5_p_hold" ]
check "R5 pending: the staged CAS shim logged the exact exit release" \
  grep -Fqx "mission release --source $missions --expect-hold $r5_p_hold" "$r5/pending-calls.log"
check "R5 pending: the hold is gone" [ -z "$(missions_hold)" ]
check "R5 pending: main moved to HEAD" [ "$(main)" = "$head" ]
check "R5 pending: the now/pending path keeps stop_unit_now SIGKILL-first (units-only plain-stop exception)" \
  bash -c '[ "$(grep -Fxc -- "--user kill --kill-whom=main --signal=SIGKILL spawn-integrate" "$1")" -ge 1 ]' _ "$SYSTEMCTL_LOG"

# ===========================================================================
# R6 heavy behavioral section: R6-1 old-head HEAD archive, R6-2 units sizing
# teeth against the fake TimeoutStopUSec seam + real PG hold state machine,
# R6-3 best-effort exit trap with an injected staged init-db failure and a
# faulting export rm. The fast harness (pr333-r6-author/scripts/fast-harness-r6.sh)
# ports the same contracts with the real debug bins and tighter fault seams.
# ===========================================================================
echo "== R6: Round 6 CR fixes (HEAD-archive pending, effective units sizing, best-effort on_exit) =="
r6=$scratch/r6
mkdir -p "$r6"
r6_snapshot() {
  cp "$out" "$r6/$1.out" 2>/dev/null || true
  cp "$SYSTEMCTL_LOG" "$r6/$1.systemctl.log" 2>/dev/null || true
}
# r6_reset_main <sha>: point the missions bare main at an arbitrary chain SHA
# (the object is reachable in the --shared clone's object store).
r6_reset_main() { git --git-dir="$missions" update-ref refs/heads/main "$1"; }
r6_head12=$(git -C "$checkout" rev-parse --short=12 "$head")
r6_old_from=$(git -C "$repo" rev-parse 5580b267b 2>/dev/null || echo "$base")
r6_old_to=$(git -C "$repo" rev-parse 32fa3f941 2>/dev/null || echo "$base")

# ---------------------------------------------------------------------------
# r6-heavy-units-hold-sizing U8a: all defaults -> eff 7260 -> need 7860.
# A seeded 4200s manual hold is Case 3 and is refused BEFORE any stop; the
# die names every sizing input and the renewal floor.
# ---------------------------------------------------------------------------
echo "-- r6-heavy-units-hold-sizing U8a: default need 7860 refuses a 4200s manual hold"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r6_u_dir=$r6/size-default-unit
r2_mode_fixture "$r6_u_dir" 4242 units
r2_seed_manual_hold 4200 "r6 sizing U8a manual 4200"
installed units
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r6_u_dir/gate-env" SPAWN_SOURCE_HOLD_SECS=7860
r6_snapshot u8a-4200
check "R6 U8a: deploy refused (status $status)" [ "$status" -ne 0 ]
check "R6 U8a: names the 7860s need" grep -qF "the deploy needs 7860s" "$out"
check "R6 U8a: basis names deploy drain 3600 and integrator default 7200/7260" \
  bash -c 'grep -qF "SPAWN_DEPLOY_DRAIN_SECS=3600" "$1" && grep -qF "SPAWN_INTEGRATE_DRAIN_SECS=7200" "$1" && grep -qF "= 7260" "$1"' _ "$out"
check "R6 U8a: basis names the empty TimeoutStopUSec -> 7260 default" \
  grep -qF "TimeoutStopUSec '<empty>' parsed as 7260s" "$out"
check "R6 U8a: advice floors the manual renewal at 7860" \
  grep -qF "SPAWN_SOURCE_HOLD_SECS at least 7860" "$out"
check "R6 U8a: no stop/kill reached the integrator" \
  bash -c '! grep -E "^--user (stop|kill) .*spawn-integrate" "$1"' _ "$SYSTEMCTL_LOG"
r6_u8a_reason=$(r2_hold_reason 2>/dev/null || true)
check "R6 U8a: the 4200s manual hold survived untouched (reason: ${r6_u8a_reason:-<empty>})" \
  [ "$r6_u8a_reason" = "r6 sizing U8a manual 4200" ]
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true

# ---------------------------------------------------------------------------
# U8b: an 8000s manual hold outlives the 7860 need -> Case 3 leaves it and the
# deploy completes with exactly one plain units stop.
# ---------------------------------------------------------------------------
echo "-- r6-heavy-units-hold-sizing U8b: an 8000s manual hold covers 7860 and the deploy succeeds"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r6_b_dir=$r6/size-8000-unit
r2_mode_fixture "$r6_b_dir" 4242 units
r2_seed_manual_hold 8000 "r6 sizing U8b manual 8000"
installed units
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r6_b_dir/gate-env" SPAWN_SOURCE_HOLD_SECS=7860
r6_snapshot u8b-8000
check "R6 U8b: deploy succeeded (status $status)" [ "$status" -eq 0 ]
check "R6 U8b: leaves the 8000s manual hold (need 7860)" \
  grep -qF "leaving the pre-existing manual hold" "$out"
# A seeded manual hold takes Case 3: the L2359 Case-1 "TTL ... covers the
# need; stop mode units" say never fires; the leave line carries the need.
check "R6 U8b: the Case-3 leave line pins the 7860s need" \
  grep -qF "the deploy needs 7860s): this deploy does not own or release it" "$out"
check "R6 U8b: exactly one plain units stop" \
  bash -c '[ "$(grep -cx -- "--user stop spawn-integrate" "$1")" -eq 1 ]' _ "$SYSTEMCTL_LOG"
check "R6 U8b: zero SIGKILL of the integrator" \
  bash -c '! grep -E "^--user kill .*spawn-integrate" "$1"' _ "$SYSTEMCTL_LOG"
r6_u8b_reason=$(r2_hold_reason 2>/dev/null || true)
check "R6 U8b: the manual hold survived the deploy (reason: ${r6_u8b_reason:-<empty>})" \
  [ "$r6_u8b_reason" = "r6 sizing U8b manual 8000" ]
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true

# ---------------------------------------------------------------------------
# U8c: TimeoutStopUSec=infinity fails closed inside the sizing helper, before
# any hold is taken and before any stop.
# ---------------------------------------------------------------------------
echo "-- r6-heavy-units-hold-sizing U8c: TimeoutStopUSec infinity dies fail-closed"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r6_c_dir=$r6/size-inf-unit
r2_mode_fixture "$r6_c_dir" 4242 units
installed units
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r6_c_dir/gate-env" FAKE_TIMEOUT_STOP_USEC=infinity
r6_snapshot u8c-infinity
check "R6 U8c: deploy refused (status $status)" [ "$status" -ne 0 ]
check "R6 U8c: names the infinity TimeoutStopUSec" \
  grep -qF "TimeoutStopUSec is 'infinity'" "$out"
check "R6 U8c: no stop/kill reached the integrator" \
  bash -c '! grep -E "^--user (stop|kill) .*spawn-integrate" "$1"' _ "$SYSTEMCTL_LOG"
check "R6 U8c: no deploy hold remains" [ -z "$(missions_hold)" ]

# ---------------------------------------------------------------------------
# U8d: SPAWN_INTEGRATE_DRAIN_SECS=86000 -> eff 86060 -> need 86660 > 86400:
# the cap die names need, cap and every input.
# ---------------------------------------------------------------------------
echo "-- r6-heavy-units-hold-sizing U8d: integrator drain 86000 -> need 86660 over cap refused"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r6_d_dir=$r6/size-cap-unit
r2_mode_fixture "$r6_d_dir" 4242 units
installed units
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r6_d_dir/gate-env" SPAWN_INTEGRATE_DRAIN_SECS=86000 \
  FAKE_TIMEOUT_STOP_USEC=
r6_snapshot u8d-cap
check "R6 U8d: deploy refused (status $status)" [ "$status" -ne 0 ]
check "R6 U8d: names need 86660 and the 86400 cap" \
  bash -c 'grep -qF "needs 86660s, above the spawn hold cap of 86400s" "$1"' _ "$out"
check "R6 U8d: basis names SPAWN_INTEGRATE_DRAIN_SECS=86000 and window 86060" \
  bash -c 'grep -qF "SPAWN_INTEGRATE_DRAIN_SECS=86000" "$1" && grep -qF "= 86060" "$1"' _ "$out"
check "R6 U8d: no stop/kill reached the integrator" \
  bash -c '! grep -E "^--user (stop|kill) .*spawn-integrate" "$1"' _ "$SYSTEMCTL_LOG"
check "R6 U8d: no deploy hold remains" [ -z "$(missions_hold)" ]

# ---------------------------------------------------------------------------
# U8e: span parser teeth end-to-end: SPAWN_INTEGRATE_DRAIN_SECS=1,
# SPAWN_DEPLOY_DRAIN_SECS=10, TimeoutStopUSec='1min 30s' -> timeout 90 wins,
# eff 90, need 690; the deploy succeeds and pins the 690s need.
# ---------------------------------------------------------------------------
echo "-- r6-heavy-units-hold-sizing U8e: '1min 30s' parses to 90 -> need 690"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r6_e_dir=$r6/size-span-unit
r2_mode_fixture "$r6_e_dir" 4242 units
installed units
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r6_e_dir/gate-env" SPAWN_INTEGRATE_DRAIN_SECS=1 \
  SPAWN_DEPLOY_DRAIN_SECS=10 FAKE_TIMEOUT_STOP_USEC='1min 30s'
r6_snapshot u8e-span
check "R6 U8e: deploy succeeded (status $status)" [ "$status" -eq 0 ]
check "R6 U8e: pins the parsed 690s need (90 + 600)" \
  grep -qF "covers the 690s need; stop mode units" "$out"
check "R6 U8e: exactly one plain units stop" \
  bash -c '[ "$(grep -cx -- "--user stop spawn-integrate" "$1")" -eq 1 ]' _ "$SYSTEMCTL_LOG"
check "R6 U8e: the deploy hold was released" [ -z "$(missions_hold)" ]

# ---------------------------------------------------------------------------
# U8f: an unparseable TimeoutStopUSec dies fail-closed.
# ---------------------------------------------------------------------------
echo "-- r6-heavy-units-hold-sizing U8f: bogus TimeoutStopUSec dies"
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"
spawn_live mission release --source "$missions" >/dev/null 2>&1 || true
r6_f_dir=$r6/size-bogus-unit
r2_mode_fixture "$r6_f_dir" 4242 units
installed units
: >"$SYSTEMCTL_LOG"
deploy PATH="$r2_warm_path" FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r6_f_dir/gate-env" FAKE_TIMEOUT_STOP_USEC=bogus-span
r6_snapshot u8f-bogus
check "R6 U8f: deploy refused (status $status)" [ "$status" -ne 0 ]
check "R6 U8f: names the unparseable span" \
  grep -qF "could not parse spawn-integrate's TimeoutStopUSec 'bogus-span'" "$out"
check "R6 U8f: no stop/kill reached the integrator" \
  bash -c '! grep -E "^--user (stop|kill) .*spawn-integrate" "$1"' _ "$SYSTEMCTL_LOG"

# ---------------------------------------------------------------------------
# r6-heavy-pending-old-head: the pending record names OLD pre-CAS chain SHAs
# (5580b267b -> 32fa3f941) while the checkout HEAD is the suite's $head.
# R6-1 must archive the checked-out HEAD (logged via the fake git argv log),
# stamp its 12-char SHA into the fake cargo build, and complete recovery.
# The missions main is reset to the pending `from` so complete_pending takes
# the "never moved main; dropped it" branch (no spawn moved call needed).
# ---------------------------------------------------------------------------
echo "-- r6-heavy-pending-old-head: old pending names, HEAD archive, CAS recovery completes"
r6_pf=$r6/pending-fakebin
r6_pt=$r6/pending-target
mkdir -p "$r6_pf" "$r6_pt"
rm -f "$live/bin/spawn.staged" "$r6/pending-cargo.log" "$r6/pending-calls.log" "$r6/git-argv.log"
installed old
: >"$SPAWN_CALLS"
: >"$SYSTEMCTL_LOG"
r6_reset_main "$r6_old_from"
verdict_over "$r6_old_from"
printf '%s %s\n' "$r6_old_from" "$r6_old_to" >"$pending"
cat >"$r6_pf/cargo" <<R6_CARGO_EOF
#!/bin/sh
echo "cargo \$*" >>"$r6/pending-cargo.log"
echo "SPAWN_BUILD_SHA=\${SPAWN_BUILD_SHA-}" >>"$r6/pending-cargo.log"
case "\${1-}" in
  fetch) exit 0 ;;
  build)
    out=\${CARGO_TARGET_DIR:-$r6_pt}
    mkdir -p "\$out/release"
    cat >"\$out/release/spawn" <<'R6_STAGED_EOF'
#!/bin/sh
# CAS probe markers (R6 old-head pending seam):
# spawn mission hold --source <path> [--reason <text>] [--if-unheld | --expect-hold <id>]
# spawn mission release --source <path> [--expect-hold <id>]
echo "\$*" >>"$r6/pending-calls.log"
exec "$scratch/real-spawn" "\$@"
R6_STAGED_EOF
    chmod 0755 "\$out/release/spawn"
    # install_build's unconditional staged copies need the other two bins.
    for b in spawn-hc spawn-node-gateway; do
      printf '#!/bin/sh\nexit 0\n' >"\$out/release/\$b"
      chmod 0755 "\$out/release/\$b"
    done
    exit 0 ;;
esac
exit 0
R6_CARGO_EOF
chmod 755 "$r6_pf/cargo"
deploy PATH="$r6_pf:$r2_warm_path" SPAWN_DEPLOY_TARGET="$r6_pt" \
  GIT_ARGV_LOG="$r6/git-argv.log" \
  FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r6/pending-gate-env" FAKE_SYSTEMD_RUN_LOG="$r6/pending-warm.args"
r6_snapshot p-old-head
check "R6 old-head pending: deploy succeeded (status $status)" [ "$status" -eq 0 ]
check "R6 old-head pending: announced the checked-out HEAD $head" \
  grep -qF "staging a CAS-capable spawn binary from the checked-out HEAD $head (" "$out"
check "R6 old-head pending: announcement names the old pending head $r6_old_to" \
  grep -qF "to complete the pending deploy named $r6_old_to" "$out"
check "R6 old-head pending: fake git archived the checked-out HEAD $head" \
  bash -c 'grep -Fqx "archive '"$head"'" "$1"' _ "$r6/git-argv.log"
check "R6 old-head pending: fake git NEVER archived the old pending to-head" \
  bash -c '! grep -F "archive '"$r6_old_to"'" "$1"' _ "$r6/git-argv.log"
check "R6 old-head pending: cargo build received SPAWN_BUILD_SHA=$r6_head12" \
  grep -qF "SPAWN_BUILD_SHA=$r6_head12" "$r6/pending-cargo.log"
check "R6 old-head pending: the pending record was removed" [ ! -e "$pending" ]
r6_p_hold=$(sed -n 's/.*(hold \([0-9][0-9]*\), TTL.*/\1/p' "$out" | head -n1)
check "R6 old-head pending: the now-path acquired a hold (hold ${r6_p_hold:-none})" [ -n "$r6_p_hold" ]
check "R6 old-head pending: the staged CAS shim logged the exact exit release" \
  grep -Fqx "mission release --source $missions --expect-hold $r6_p_hold" "$r6/pending-calls.log"
check "R6 old-head pending: the hold is gone" [ -z "$(missions_hold)" ]
# Restore the standard fixture main for any later suite tail.
git --git-dir="$missions" update-ref refs/heads/main "$base"
verdict_over "$base"

# ---------------------------------------------------------------------------
# r6-heavy-onexit-rm-fault: the staged binary fails `init-db` after the
# integrator is stopped (R6-3 injection point), and a sequence-aware fake rm
# faults the trap's export-dir removal. The R6 hardened trap must still
# restart the stopped integrator and release the exact hold through the
# CAS-capable staged binary; the deploy ends non-zero.
# ---------------------------------------------------------------------------
echo "-- r6-heavy-onexit-rm-fault: post-stop init-db failure + trap rm fault still restarts and releases"
r6_of=$r6/onexit-fakebin
r6_ot=$r6/onexit-target
mkdir -p "$r6_of" "$r6_ot"
rm -f "$live/bin/spawn.staged" "$r6/onexit-cargo.log" "$r6/onexit-calls.log" "$r6/rm.log" "$r6/rm.state"
installed old
cat >"$r6_of/cargo" <<R6_OE_CARGO_EOF
#!/bin/sh
echo "cargo \$*" >>"$r6/onexit-cargo.log"
case "\${1-}" in
  fetch) exit 0 ;;
  build)
    out=\${CARGO_TARGET_DIR:-$r6_ot}
    mkdir -p "\$out/release"
    cat >"\$out/release/spawn" <<'R6_OE_STAGED_EOF'
#!/bin/sh
# CAS probe markers (R6 on_exit fault seam):
# spawn mission hold --source <path> [--reason <text>] [--if-unheld | --expect-hold <id>]
# spawn mission release --source <path> [--expect-hold <id>]
echo "\$*" >>"$r6/onexit-calls.log"
if [ "\${1-}" = init-db ] && [ -n "\${R6_FAIL_STAGED_INITDB-}" ]; then
  echo "spawn.staged: injected init-db failure" >&2
  exit 1
fi
exec "$scratch/real-spawn" "\$@"
R6_OE_STAGED_EOF
    chmod 0755 "\$out/release/spawn"
    # The other staged artifacts are empty stand-ins so install_build's
    # copies do not abort before the init-db injection point is reached.
    for b in spawn-hc spawn-node-gateway; do
      printf '#!/bin/sh\nexit 0\n' >"\$out/release/\$b"
      chmod 0755 "\$out/release/\$b"
    done
    mkdir -p "\$out/web-dist"
    exit 0 ;;
esac
exit 0
R6_OE_CARGO_EOF
cat >"$r6_of/rm" <<'R6_OE_RM_EOF'
#!/bin/sh
echo "rm $*" >>"$R6_RM_LOG"
case "$*" in
  *spawn-deploy-export-*)
    n=0; [ -f "$R6_RM_STATE" ] && n=$(cat "$R6_RM_STATE" 2>/dev/null || echo 0)
    n=$((n + 1)); echo "$n" >"$R6_RM_STATE"
    # Fault the LAST export-dir removal of the run (the EXIT trap's guarded
    # rm). In this main-flow scenario the export dir is removed at the build
    # reset (ordinal 1, deploy.sh:2754) and then by the trap (ordinal 2).
    if [ "$n" = "${R6_RM_FAIL_ORDINAL:-2}" ]; then
      echo "rm: R6 injected export-rm fault (ordinal $n)" >&2
      exit 1
    fi ;;
esac
exec /bin/rm "$@"
R6_OE_RM_EOF
chmod 755 "$r6_of/cargo" "$r6_of/rm"
: >"$SYSTEMCTL_LOG"
deploy PATH="$r6_of:$r2_warm_path" SPAWN_DEPLOY_TARGET="$r6_ot" \
  R6_FAIL_STAGED_INITDB=1 R6_RM_LOG="$r6/rm.log" R6_RM_STATE="$r6/rm.state" \
  R6_RM_FAIL_ORDINAL=2 \
  FAKE_INTEGRATOR_INACTIVE= FAKE_INTEGRATOR_PID=4242 \
  SPAWN_GATE_ENV_FILE="$r6/onexit-gate-env" FAKE_SYSTEMD_RUN_LOG="$r6/onexit-warm.args"
r6_snapshot onexit-rm-fault
check "R6 U10: the faulted deploy ended non-zero (status $status)" [ "$status" -ne 0 ]
check "R6 U10: the injected init-db failure is in the output" \
  grep -qF "injected init-db failure" "$out"
check "R6 U10: the trap restarted the stopped services" \
  grep -qE "^  \| deploy: failed .* restarting the services|restarting the services" "$out"
check "R6 U10: a restart argv reached the fake systemctl" \
  bash -c 'grep -E "^--user restart (spawn-loop spawn-integrate|spawn-loop spawn-integrate spawn-serve)" "$1" | head -1 | grep -q .' _ "$SYSTEMCTL_LOG"
r6_oe_hold=$(sed -n 's/.*(hold \([0-9][0-9]*\), TTL.*/\1/p' "$out" | head -n1)
check "R6 U10: the decision-time hold was acquired (hold ${r6_oe_hold:-none})" [ -n "$r6_oe_hold" ]
check "R6 U10: the exit release went through the staged CAS shim with the exact id" \
  grep -Fqx "mission release --source $missions --expect-hold $r6_oe_hold" "$r6/onexit-calls.log"
check "R6 U10: the hold is gone" [ -z "$(missions_hold)" ]
check "R6 U10: the injected export-rm fault was observed" \
  grep -qF "R6 injected export-rm fault" "$out"
r6_u10_finished=$(finished 2>/dev/null | grep -c "^false " || true)
check "R6 U10: the trap still reached record_finished (deploy.finished row count=$r6_u10_finished)" \
  [ "$r6_u10_finished" -ge 1 ]

echo "== R6 heavy scenarios done =="

echo "== R5 heavy scenarios done =="

echo
if [ "$failures" -eq 0 ]; then echo "test-deploy: all passed"; else echo "test-deploy: $failures failed"; exit 1; fi
