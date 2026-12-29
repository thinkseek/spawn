#!/usr/bin/env bash
# Offline & live-PG contract suite for deploy/deploy.sh:
#   1. Scratch-home isolation guard (refuses real home).
#   2. Phase 2 opt-in cutover, precheck & reversible rollback (offline sandbox):
#      - unknown SPAWN_DEPLOY_EDGE_MODE fails closed before lock/systemctl
#      - read-only --check-phase2-cutover pass + fail-closed table (missing bin,
#        missing unit, spawn.env/DATABASE_URL leaks, missing LoadCredential,
#        bad/symlink node-edge.env) with zero secret sentinel leaks
#      - default legacy mode restart & go-uds cutover strict ordering
#      - fail-closed on core.sock timeout & reversible rollback go-uds -> legacy
#      - pid_listens_uds ownership (link/direct vs rogue) & node-edge.env 0600
#   3. Offline 3-slot multi-arch gate wiring (gate-fetch -> deploy -> controller).
#   4. Full PG/build E2E checks (disk guard, deploy lock, spawn.env syntax,
#      node_modules/ tracking) when test-database.url & web/node_modules exist.
set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
PROG=test-deploy
# shellcheck source=deploy/backup/lib.sh
. "$repo/deploy/backup/lib.sh"
# shellcheck source=deploy/test-common.sh
. "$repo/deploy/test-common.sh"

scratch=$(mktemp -d "${TMPDIR:-/tmp}/spawn-deploy-test.XXXXXX")
db=""
cleanup() {
  pkill -f "$scratch/p2/" >/dev/null 2>&1 || true
  [ -z "${sbx_sentinel-}" ] || rm -f -- "$sbx_sentinel" 2>/dev/null || true
  if [ -n "$db" ] && [ -n "${test_url-}" ]; then
    with_db "$test_url" psql -XAtq -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" >/dev/null 2>&1 || true
  fi
  chmod -R u+w "$scratch" 2>/dev/null || true
  rm_tree "$scratch"
  [ -z "${p2_runtime-}" ] || rm_tree "$p2_runtime"
}
trap cleanup EXIT

real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
export CARGO_HOME=${CARGO_HOME:-$real_home/.cargo} RUSTUP_HOME=${RUSTUP_HOME:-$real_home/.rustup}
fake_home=$scratch/home
mkdir -p "$fake_home/.config" "$fake_home/.cache" "$fake_home/.local/share"
export HOME=$fake_home XDG_CACHE_HOME=$fake_home/.cache XDG_CONFIG_HOME=$fake_home/.config XDG_DATA_HOME=$fake_home/.local/share
export SPAWN_DEPLOY_SCANNER_DIR=$scratch/scanner SPAWN_DEPLOY_REDACT_DIR=$scratch/redact
live=$scratch/live

guard_scratch_home "$scratch" "$real_home" HOME live XDG_CACHE_HOME XDG_CONFIG_HOME XDG_DATA_HOME
rc=0; (HOME=$real_home; guard_scratch_home "$scratch" "$real_home" HOME) 2>"$scratch/guard.err" || rc=$?
assert_eq "home guard refuses real home (rc=2)" "$rc" "2"

# ---------------------------------------------------------------------------
# Phase 2 offline sandbox: precheck, legacy, go-uds cutover, timeout, rollback
# ---------------------------------------------------------------------------
p2=$scratch/p2
# Keep AF_UNIX sun_path under the 108-byte limit even with a long TMPDIR; guard_scratch_home
# only checks HOME/live/XDG_*, not this short socket runtime dir.
p2_runtime=$(mktemp -d "/tmp/sp2.XXXXXX")
p2_home=$p2/home p2_live=$p2/live p2_units=$p2/home/.config/systemd/user p2_bin=$p2/bin p2_state=$p2/state
mkdir -p "$p2_home/.config" "$p2_home/.cache" "$p2_home/.local/share" "$p2_units" "$p2_runtime/spawn" "$p2_live/bin" "$p2_bin" "$p2_state"
mk_exec "$p2_live/bin/spawn-node" '#!/bin/sh
exit 0'
P2_SYSTEMCTL_LOG=$p2/systemctl.log
P2_CORE_SOCK=$p2_runtime/spawn/core.sock
P2_CORE_PID=$p2/core.pid
P2_OUT_SOCK=$p2_runtime/spawn/out.sock
P2_MARKER=$p2_live/phase2-rollback.pending

read -r p2_serve_port p2_gw_port p2_jev_port <<<"$(python3 -I -c 'import socket; ss=[socket.socket() for _ in range(3)]; [s.bind(("127.0.0.1",0)) for s in ss]; print(" ".join(str(s.getsockname()[1]) for s in ss))')"
P2_SERVE_ADDR=127.0.0.1:$p2_serve_port P2_GW_ADDR=127.0.0.1:$p2_gw_port P2_JEV_ADDR=127.0.0.1:$p2_jev_port

# Stand-in HTTP front & core socket servers
P2_FRONT_PY=$p2/front.py
cat >"$P2_FRONT_PY" <<'PY'
import os, socket, sys, time
kind, where = sys.argv[1], sys.argv[2]
deadline = time.time() + 60
if kind == "uds":
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try: os.unlink(where)
    except FileNotFoundError: pass
    s.bind(where)
else:
    h, _, p = where.rpartition(":")
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    for i in range(100):
        try: s.bind((h, int(p))); break
        except OSError:
            if i == 99: raise
            time.sleep(0.05)
s.listen(16); s.settimeout(0.5)
while time.time() < deadline:
    try: c, _ = s.accept()
    except socket.timeout: continue
    try:
        c.settimeout(2)
        words = c.recv(65536).split(b"\r\n", 1)[0].split(b" ")
        path = words[1].decode("latin-1") if len(words) > 1 else "/"
        st = "200 OK" if path in ("/", "/healthz", "/out/v1/health") else "404 Not Found"
        c.sendall(f"HTTP/1.1 {st}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}".encode())
    except OSError: pass
    c.close()
PY

P2_CORE_PY=$p2/core.py
cat >"$P2_CORE_PY" <<'PY'
import os, socket, sys, time
sock_path, pid_file, answers, mode = sys.argv[1], sys.argv[2], sys.argv[3] == "1", sys.argv[4]
time.sleep(0.15)
os.makedirs(os.path.dirname(sock_path), exist_ok=True)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
if mode == "link":
    tmp = os.path.join(os.path.dirname(sock_path), f".core.sock.tmp.{os.getpid()}.0")
    s.bind(tmp); os.chmod(tmp, 0o600); os.link(tmp, sock_path); os.unlink(tmp)
else:
    try: os.unlink(sock_path)
    except FileNotFoundError: pass
    s.bind(sock_path); os.chmod(sock_path, 0o600)
s.listen(16); s.settimeout(0.5)
open(pid_file, "w").write(f"{os.getpid()}\n")
deadline = time.time() + 20
while time.time() < deadline:
    try: c, _ = s.accept()
    except socket.timeout: continue
    if answers:
        try: c.settimeout(2); c.recv(4096); c.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
        except OSError: pass
    c.close()
PY

cat >"$p2_bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >>"$P2_SYSTEMCTL_LOG"
norm() { case $1 in *.service|*.socket|*.path|*.timer|*.target) printf '%s' "$1" ;; *) printf '%s.service' "$1" ;; esac; }
front_stop() { f=$P2_STATE_DIR/${1%.service}.front.pid; [ -f "$f" ] || return 0; kill "$(cat "$f")" >/dev/null 2>&1 || true; rm -f "$f"; }
front_start() {
  case ${1%.service} in
    spawn-serve|spawn-node-edge) kind=tcp where=${P2_SERVE_ADDR-} ;;
    spawn-node-gateway|spawn-node-gw) kind=tcp where=${P2_GW_ADDR-} ;;
    spawn-jev-relay) kind=tcp where=${P2_JEV_ADDR-} ;;
    spawn-node-out) kind=uds where=${P2_OUT_SOCK-} ;;
    *) return 0 ;;
  esac
  [ -n "$where" ] && [ -n "${P2_FRONT_PY-}" ] || return 0
  front_stop "$1"
  python3 -I "$P2_FRONT_PY" "$kind" "$where" </dev/null >/dev/null 2>&1 &
  echo "$!" >"$P2_STATE_DIR/${1%.service}.front.pid"
}
load_state() {
  if [ -e "$P2_STATE_DIR/$1.masked" ]; then echo masked
  elif [ -e "$P2_STATE_DIR/$1.active" ] || [ -e "$P2_STATE_DIR/$1.installed" ] || [ -f "${SPAWN_UNIT_DIR:-/nonexistent}/$1" ]; then echo loaded
  else echo not-found; fi
}
active_state() { [ -e "$P2_STATE_DIR/$1.active" ] && echo active || echo inactive; }
main_pid() {
  local f p; [ "$1" = spawn-core.service ] && f=$P2_CORE_PID || f=$P2_STATE_DIR/${1%.service}.front.pid
  p=$(cat "$f" 2>/dev/null || true)
  [ -e "$P2_STATE_DIR/$1.active" ] && [ -n "$p" ] && kill -0 "$p" 2>/dev/null && echo "$p" || echo 0
}
[ "${1-}" = --user ] && shift || exit 0
cmd=${1-}; [ -n "$cmd" ] && shift || exit 0
case $cmd in
  daemon-reload) exit 0 ;;
  is-active) [ "${1-}" = --quiet ] && shift || true; [ -e "$P2_STATE_DIR/$(norm "${1-}").active" ] && exit 0 || exit 3 ;;
  show)
    props='' u='' val=0
    for a in "$@"; do case $a in --property=*) props="$props ${a#--property=}" ;; --value) val=1 ;; *) u=$(norm "$a") ;; esac; done
    for prop in $props; do
      case $prop in
        LoadState) v=$(load_state "$u") ;; ActiveState) v=$(active_state "$u") ;;
        SubState) [ "$(active_state "$u")" = active ] && v=running || v=dead ;;
        MainPID) v=$(main_pid "$u") ;; *) v='' ;;
      esac
      [ "$val" = 1 ] && echo "$v" || echo "$prop=$v"
    done ;;
  stop)
    for u in "$@"; do u=$(norm "$u"); [ "$(load_state "$u")" != not-found ] || exit 5; done
    for u in "$@"; do
      u=$(norm "$u"); rm -f "$P2_STATE_DIR/$u.active"; front_stop "$u"
      if [ "$u" = spawn-core.service ] && [ -f "$P2_CORE_PID" ]; then
        kill "$(cat "$P2_CORE_PID" 2>/dev/null || true)" >/dev/null 2>&1 || true; rm -f "$P2_CORE_PID" "$P2_CORE_SOCK"
      fi
    done ;;
  restart|try-restart)
    for u in "$@"; do
      u=$(norm "$u"); [ ! -e "$P2_STATE_DIR/$u.masked" ] || exit 1
      : >"$P2_STATE_DIR/$u.active"
      if [ "$u" = spawn-core.service ]; then
        [ ! -f "$P2_CORE_PID" ] || kill "$(cat "$P2_CORE_PID" 2>/dev/null || true)" >/dev/null 2>&1 || true
        rm -f "$P2_CORE_PID"
        if [ "${P2_CREATE_CORE_SOCK-1}" = 1 ]; then
          rm -f "$P2_CORE_SOCK"
          python3 -I "${P2_FRONT_PY%/*}/core.py" "$P2_CORE_SOCK" "$P2_CORE_PID" "${P2_CORE_ANSWERS-1}" "${P2_CORE_BIND-link}" </dev/null >/dev/null 2>&1 &
        fi
      else front_start "$u"; fi
    done ;;
esac
EOF
chmod 755 "$p2_bin/systemctl"

p2_front_dropins() {
  local spec u k a
  for spec in spawn-serve.service:SPAWN_SERVE_ADDRESS:$P2_SERVE_ADDR spawn-node-edge.service:SPAWN_SERVE_ADDRESS:$P2_SERVE_ADDR \
              spawn-node-gateway.service:SPAWN_NODE_GATEWAY_LISTEN:$P2_GW_ADDR spawn-node-gw.service:SPAWN_NODE_GATEWAY_LISTEN:$P2_GW_ADDR \
              spawn-jev-relay.service:JEV_RELAY_ADDRESS:$P2_JEV_ADDR; do
    u=${spec%%:*}; k=${spec#*:}; a=${k#*:}; k=${k%%:*}
    mkdir -p "$p2_units/$u.d"; printf '[Service]\nEnvironment=%s=%s\n' "$k" "$a" >"$p2_units/$u.d/90-p2-front.conf"
  done
}
p2_reset() {
  local f; for f in "$p2_state"/*.front.pid; do [ -f "$f" ] && kill "$(cat "$f")" >/dev/null 2>&1 || true; done
  [ -f "$P2_CORE_PID" ] && kill "$(cat "$P2_CORE_PID" 2>/dev/null || true)" >/dev/null 2>&1 || true
  rm_tree "$p2_state" "$p2_units"; mkdir -p "$p2_state" "$p2_units"
  rm -f "$P2_OUT_SOCK" "$P2_SYSTEMCTL_LOG" "$P2_MARKER" "$P2_CORE_PID" "$P2_CORE_SOCK"
  p2_front_dropins
}
p2_env_run() {
  (cd "$repo" && HOME=$p2_home XDG_CONFIG_HOME=$p2_home/.config XDG_CACHE_HOME=$p2_home/.cache XDG_DATA_HOME=$p2_home/.local/share \
    XDG_RUNTIME_DIR=$p2_runtime SPAWN_UNIT_DIR=$p2_units SPAWN_LIVE=$p2_live PATH="$p2_bin:$PATH" \
    P2_STATE_DIR=$p2_state P2_SYSTEMCTL_LOG=$P2_SYSTEMCTL_LOG P2_CORE_SOCK=$P2_CORE_SOCK P2_CORE_PID=$P2_CORE_PID \
    P2_FRONT_PY=$P2_FRONT_PY P2_SERVE_ADDR=$P2_SERVE_ADDR P2_GW_ADDR=$P2_GW_ADDR P2_JEV_ADDR=$P2_JEV_ADDR P2_OUT_SOCK=$P2_OUT_SOCK "$@")
}

# 1. Invalid SPAWN_DEPLOY_EDGE_MODE fails closed
p2_reset; : >"$P2_SYSTEMCTL_LOG"
rc=0; p2_env_run env SPAWN_DEPLOY_EDGE_MODE=bogus bash "$repo/deploy/deploy.sh" --main >"$p2/bogus.out" 2>&1 || rc=$?
check "unknown SPAWN_DEPLOY_EDGE_MODE refused" [ "$rc" -ne 0 ]
assert_grep "names valid edge modes" "SPAWN_DEPLOY_EDGE_MODE must be 'legacy' or 'go-uds'" "$p2/bogus.out"
check "no deploy.lock or systemctl on bogus mode" bash -c '[ ! -e "$1/deploy.lock" ] && [ ! -s "$2" ]' _ "$p2_live" "$P2_SYSTEMCTL_LOG"

# 2. Read-only --check-phase2-cutover pass + fail-closed table (zero secret sentinel leaks)
rc=0; p2_env_run bash "$repo/deploy/deploy.sh" --check-phase2-cutover "$repo/deploy/systemd" >"$p2/pc-ok.out" 2>&1 || rc=$?
assert_eq "--check-phase2-cutover passes on repo units" "$rc" "0"
assert_grep "reports precheck ok" "phase2 cutover precheck ok" "$p2/pc-ok.out"

rc=0; p2_env_run env SPAWN_NODE_BIN="$p2/missing" bash "$repo/deploy/deploy.sh" --check-phase2-cutover "$repo/deploy/systemd" >"$p2/pc-bin.out" 2>&1 || rc=$?
check "precheck rejects missing spawn-node" [ "$rc" -ne 0 ]
assert_grep "names missing spawn-node" "missing executable spawn-node binary" "$p2/pc-bin.out"

p2_bad=$p2/bad-units
p2_edge_env=$p2_home/.config/spawn/node-edge.env
mkdir -p "$p2_home/.config/spawn"
for bad_case in missing-unit edge-spawn-env out-db-url dropin-db-url no-loadcred env-db-url env-symlink; do
  rm_tree "$p2_bad" "$p2_units/spawn-node-edge.service.d" "$p2_edge_env"
  mkdir -p "$p2_bad"; cp "$repo"/deploy/systemd/spawn-core.service "$repo"/deploy/systemd/spawn-node-*.service "$p2_bad"/
  case "$bad_case" in
    missing-unit) rm -f "$p2_bad/spawn-node-gw.service" ;;
    edge-spawn-env) printf 'EnvironmentFile=%s/spawn.env\n# P2_LEAK_SENTINEL\n' "$p2_live" >>"$p2_bad/spawn-node-edge.service" ;;
    out-db-url) printf 'Environment=SPAWN_DATABASE_URL=P2_LEAK_SENTINEL\n' >>"$p2_bad/spawn-node-out.service" ;;
    dropin-db-url) mkdir -p "$p2_units/spawn-node-edge.service.d"; printf '[Service]\nEnvironment=SPAWN_DATABASE_URL=P2_LEAK_SENTINEL\n' >"$p2_units/spawn-node-edge.service.d/99.conf" ;;
    no-loadcred) grep -v '^LoadCredential=' "$p2_bad/spawn-node-out.service" >"$p2_bad/t" && mv "$p2_bad/t" "$p2_bad/spawn-node-out.service" ;;
    env-db-url) printf 'SPAWN_DATABASE_URL=postgres://u:P2_LEAK_SENTINEL@h/d\n' >"$p2_edge_env"; chmod 600 "$p2_edge_env" ;;
    env-symlink) printf 'SPAWN_SERVE_TOKEN=P2_LEAK_SENTINEL\n' >"$p2/t.env"; ln -s "$p2/t.env" "$p2_edge_env" ;;
  esac
  rc=0; p2_env_run bash "$repo/deploy/deploy.sh" --check-phase2-cutover "$p2_bad" >"$p2/pc-bad.out" 2>&1 || rc=$?
  check "precheck refuses $bad_case" [ "$rc" -ne 0 ]
  assert_not_grep "precheck leaks zero secrets ($bad_case)" "P2_LEAK_SENTINEL" "$p2/pc-bad.out"
done
rm -f "$p2_edge_env"

# 3. Default legacy restart leaves Phase 2 units absent
p2_reset; for u in spawn-loop spawn-integrate spawn-serve; do : >"$p2_state/$u.active"; done
rc=0; p2_env_run bash -c 'unset SPAWN_DEPLOY_EDGE_MODE; . "$1/deploy/deploy.sh"; sync_units_for_deploy "$1/deploy/systemd" >/dev/null && restart' _ "$repo" >"$p2/leg.out" 2>&1 || rc=$?
assert_eq "legacy mode restart rc=0" "$rc" "0"
check "legacy restarted without stopping or installing spawn-core" bash -c 'grep -qx -- "--user restart spawn-loop spawn-integrate spawn-serve" "$1" && ! grep -q " stop " "$1" && [ ! -e "$2/spawn-core.service" ]' _ "$P2_SYSTEMCTL_LOG" "$p2_units"

# 4. go-uds cutover, node-edge.env provisioning (0600, token-only), timeout fail-closed, rollback -> legacy
p2_reset
printf 'SPAWN_DATABASE_URL=postgres://u:DBSECRET@h/d\nSPAWN_SERVE_TOKEN=TOK123\n' >"$p2_live/spawn.env"; chmod 600 "$p2_live/spawn.env"
for u in spawn-loop spawn-integrate spawn-serve.socket spawn-serve.service spawn-node-gateway.service spawn-jev-relay.service spawn-jev-relay.path; do : >"$p2_state/$u.active"; done
: >"$P2_MARKER"
rc=0; p2_env_run env P2_CREATE_CORE_SOCK=1 SPAWN_DEPLOY_EDGE_MODE=go-uds SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=5 \
  bash -c '. "$1/deploy/deploy.sh"; check_phase2_cutover "$1/deploy/systemd" && sync_units_for_deploy "$1/deploy/systemd" && restart' _ "$repo" >"$p2/go.out" 2>&1 || rc=$?
assert_eq "go-uds cutover rc=0" "$rc" "0"
check "go-uds cleared rollback marker & activated all 4 Phase 2 units" bash -c '[ ! -e "$1" ] && [ -e "$2/spawn-core.service.active" ] && [ -e "$2/spawn-node-edge.service.active" ] && [ -e "$2/spawn-node-gw.service.active" ] && [ -e "$2/spawn-node-out.service.active" ]' _ "$P2_MARKER" "$p2_state"
check "go-uds stopped legacy fronts" bash -c '[ ! -e "$1/spawn-serve.service.active" ] && [ ! -e "$1/spawn-node-gateway.service.active" ] && [ ! -e "$1/spawn-jev-relay.service.active" ]' _ "$p2_state"
check "node-edge.env 0600 with ONLY SPAWN_SERVE_TOKEN" bash -c '[ "$(stat -c %a "$1")" = 600 ] && grep -q "SPAWN_SERVE_TOKEN=TOK123" "$1" && ! grep -q "DBSECRET" "$1"' _ "$p2_edge_env"

# Reversible rollback go-uds -> legacy
rc=0; p2_env_run env SPAWN_DEPLOY_EDGE_MODE=legacy \
  bash -c '. "$1/deploy/deploy.sh"; sync_units_for_deploy "$1/deploy/systemd" && restart' _ "$repo" >"$p2/rb.out" 2>&1 || rc=$?
assert_eq "reversible rollback go-uds->legacy rc=0" "$rc" "0"
check "rollback stopped Phase 2 & restored legacy fronts" bash -c '[ ! -e "$1/spawn-core.service.active" ] && [ ! -e "$1/spawn-node-edge.service.active" ] && [ -e "$1/spawn-serve.service.active" ] && [ -e "$1/spawn-node-gateway.service.active" ]' _ "$p2_state"

# Fail-closed when core.sock times out (legacy untouched, Go fronts never started)
p2_reset
for u in spawn-loop spawn-integrate spawn-serve.service spawn-node-gateway.service; do : >"$p2_state/$u.active"; done
rc=0; p2_env_run env P2_CREATE_CORE_SOCK=0 SPAWN_DEPLOY_EDGE_MODE=go-uds SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS=1 \
  bash -c '. "$1/deploy/deploy.sh"; check_phase2_cutover "$1/deploy/systemd" && sync_units_for_deploy "$1/deploy/systemd" && restart' _ "$repo" >"$p2/to.out" 2>&1 || rc=$?
check "go-uds timeout fails closed" [ "$rc" -ne 0 ]
check "timeout leaves legacy active & Go fronts unstarted" bash -c '[ -e "$1/spawn-serve.service.active" ] && [ ! -e "$1/spawn-node-edge.service.active" ]' _ "$p2_state"

p2_reset; rm_tree "$p2"

# ---------------------------------------------------------------------------
# Offline multi-arch 3-gate-slot wiring (gate-fetch -> deploy -> controller)
# ---------------------------------------------------------------------------
check "deploy.sh, controller.sh & gate-fetch.sh pass bash -n" bash -c 'bash -n "$1/deploy/deploy.sh" && bash -n "$1/deploy/controller.sh" && bash -n "$1/scripts/rsi/gate-fetch.sh"' _ "$repo"
check "pinned gate manifest validates" "$repo/scripts/rsi/gate-fetch.sh" --check-manifest
for row in \
  "deploy stages legacy slot|--install-to spawn-gate \"\$gate_staged\"|deploy/deploy.sh" \
  "deploy stages x86_64 slot|--platform linux-x86_64 --install-to spawn-gate \"\$gate_x86_staged\"|deploy/deploy.sh" \
  "deploy stages aarch64 slot|--platform linux-aarch64 --install-to spawn-gate \"\$gate_arm_staged\"|deploy/deploy.sh" \
  "deploy reverifies x86_64|--platform linux-x86_64 --verify-file spawn-gate \"\$gate_x86_staged\"|deploy/deploy.sh" \
  "deploy reverifies aarch64|--platform linux-aarch64 --verify-file spawn-gate \"\$gate_arm_staged\"|deploy/deploy.sh" \
  "deploy passes platform slots|--gate-linux-x86_64 \"\$gate_x86_staged\"|deploy/deploy.sh" \
  "controller installs x86_64|install -T -m 0755 -- \"\$gate_x86\" \"\$tmp/bin/spawn-gate-linux-x86_64\"|deploy/controller.sh" \
  "controller installs aarch64|install -T -m 0755 -- \"\$gate_arm\" \"\$tmp/bin/spawn-gate-linux-aarch64\"|deploy/controller.sh" \
  "controller fingerprints gate-set|spawn-controller-gate-set-v1|deploy/controller.sh"; do
  IFS='|' read -r lbl needle rel <<<"$row"
  assert_grep "offline wiring: $lbl" "$needle" "$repo/$rel"
done

# ---------------------------------------------------------------------------
# Sandbox mask contract (scripts/sandbox.sh): /run, /var/run, /var/tmp and
# /var/backups are masked; sandbox_fetch uses a disposable CARGO_HOME and
# never exposes writable host directories.
# ---------------------------------------------------------------------------
sbx_bin=$scratch/sandbox-bin
sbx_args=$scratch/sandbox-args
mkdir -p "$sbx_bin" "$scratch/sandbox-work" "$scratch/tmp"
cat >"$sbx_bin/bwrap" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$@" >"$SANDBOX_ARGS_OUT"
exit 0
EOF
chmod 755 "$sbx_bin/bwrap"
sbx_has_pair() {
  awk -v a="$1" -v b="$2" 'prev == a && $0 == b { found = 1 } { prev = $0 } END { exit !found }' "$sbx_args"
}
sbx_has_triple() {
  awk -v a="$1" -v b="$2" -v c="$3" \
    'p2 == a && p1 == b && $0 == c { found = 1 } { p2 = p1; p1 = $0 } END { exit !found }' "$sbx_args"
}
sbx_pair_line() {
  awk -v a="$1" -v b="$2" 'prev == a && $0 == b && !done { print NR; done = 1 } { prev = $0 }' "$sbx_args"
}
sbx_env_value() {
  python3 -I -c 'import sys
a = sys.stdin.read().splitlines()
for i in range(len(a) - 2):
    if a[i] == "--setenv" and a[i + 1] == sys.argv[1]:
        print(a[i + 2]); break' "$1" <"$sbx_args"
}
(
  PATH="$sbx_bin:$PATH" SANDBOX_ARGS_OUT="$sbx_args" HOME="$fake_home" TMPDIR="$scratch/tmp" \
    bash -c '. "$1/scripts/sandbox.sh"; sandbox_run "$2" sh -c true' _ "$repo" "$scratch/sandbox-work"
) >/dev/null 2>&1
check "sandbox_run masks /run with tmpfs" sbx_has_pair --tmpfs /run
if [ -d /var/tmp ] && [ ! -L /var/tmp ]; then
  check "sandbox_run masks /var/tmp with tmpfs" sbx_has_pair --tmpfs /var/tmp
fi
if [ -d /var/run ] && [ ! -L /var/run ]; then
  check "sandbox_run masks /var/run with tmpfs" sbx_has_pair --tmpfs /var/run
fi
if [ -d /var/backups ] && [ ! -L /var/backups ]; then
  check "sandbox_run masks /var/backups with tmpfs" sbx_has_pair --tmpfs /var/backups
fi
check "sandbox_run masks HOME with tmpfs" sbx_has_pair --tmpfs "$fake_home"
check "deploy fetches crates through sandbox_fetch" \
  grep -q 'sandbox_fetch "$export_dir" cargo fetch --locked' "$repo/deploy/deploy.sh"
(
  PATH="$sbx_bin:$PATH" SANDBOX_ARGS_OUT="$sbx_args" HOME="$fake_home" TMPDIR="$scratch/tmp" \
    CARGO_HOME="$scratch/cargo-home" \
    bash -c '. "$1/scripts/sandbox.sh"; sandbox_fetch "$2" cargo fetch --locked --manifest-path "$2/Cargo.toml" -q' \
    _ "$repo" "$scratch/sandbox-work"
) >/dev/null 2>&1
check "sandbox_fetch masks /run with tmpfs" sbx_has_pair --tmpfs /run
check "sandbox_fetch masks /tmp with tmpfs" sbx_has_pair --tmpfs /tmp
check "sandbox_fetch masks HOME with tmpfs" sbx_has_pair --tmpfs "$fake_home"
check "sandbox_fetch keeps network (no --unshare-net)" \
  bash -c '! grep -qx -- "--unshare-net" "$1"' _ "$sbx_args"
fetch_cargo_home=$(sbx_env_value CARGO_HOME)
case "$fetch_cargo_home" in
  */spawn-fetch-home.*) pass "sandbox_fetch sets disposable CARGO_HOME" ;;
  *) fail "sandbox_fetch disposable CARGO_HOME (got '$fetch_cargo_home')" ;;
esac
check "sandbox_fetch masks /tmp BEFORE binding fetch home" \
  bash -c '[ -n "$1" ] && [ -n "$2" ] && [ "$1" -lt "$2" ]' \
  _ "$(sbx_pair_line --tmpfs /tmp)" "$(sbx_pair_line --bind "$fetch_cargo_home")"
check "sandbox_fetch binds disposable CARGO_HOME rw" \
  sbx_has_triple --bind "$fetch_cargo_home" "$fetch_cargo_home"
check "sandbox_fetch binds export tree read-only" \
  sbx_has_triple --ro-bind "$scratch/sandbox-work" "$scratch/sandbox-work"
check "sandbox_fetch runs from scratch cwd" \
  awk -v h="$fetch_cargo_home/work" 'prev == "--chdir" && $0 == h { found = 1 } { prev = $0 } END { exit !found }' "$sbx_args"
# Host .cargo entries on ancestors of a non-/tmp TMPDIR fetch home are masked too.
mkdir -p "$scratch/tmp/.cargo"
printf '[registries.crates-io]\ncredential-provider = "cargo:token"\n' >"$scratch/tmp/.cargo/config.toml"
(
  PATH="$sbx_bin:$PATH" SANDBOX_ARGS_OUT="$sbx_args" HOME="$fake_home" TMPDIR="$scratch/tmp" \
    CARGO_HOME="$scratch/cargo-home" \
    bash -c '. "$1/scripts/sandbox.sh"; sandbox_fetch "$2" cargo fetch --locked' \
    _ "$repo" "$scratch/sandbox-work"
) >/dev/null 2>&1
check "sandbox_fetch masks host ancestor .cargo config" sbx_has_pair --tmpfs "$scratch/tmp/.cargo"
rm_tree "$scratch/tmp/.cargo"
custom_cargo=$scratch/custom-cargo
mkdir -p "$scratch/reltmp" "$custom_cargo"
printf '[registries.crates-io]\ncredential-provider = "cargo:token"\n' >"$custom_cargo/config.toml"
( cd "$scratch" && PATH="$sbx_bin:$PATH" SANDBOX_ARGS_OUT="$sbx_args" HOME="$fake_home" TMPDIR=reltmp CARGO_HOME="$scratch/cargo-home" timeout 10 bash -c '. "$1/scripts/sandbox.sh"; sandbox_fetch "$2" cargo fetch --locked' _ "$repo" "$scratch/sandbox-work" ) >/dev/null 2>&1
check "sandbox_fetch resolves relative TMPDIR fetch home to absolute" bash -c 'case "$1" in /?*/reltmp/spawn-fetch-home.*) exit 0;; *) exit 1;; esac' _ "$(sbx_env_value CARGO_HOME)"
( PATH="$sbx_bin:$PATH" SANDBOX_ARGS_OUT="$sbx_args" HOME="$fake_home" TMPDIR="$scratch/tmp" CARGO_HOME="$custom_cargo" bash -c '. "$1/scripts/sandbox.sh"; sandbox_fetch "$2" cargo fetch --locked' _ "$repo" "$scratch/sandbox-work" ) >/dev/null 2>&1
check "sandbox_fetch masks custom CARGO_HOME outside HOME" sbx_has_pair --tmpfs "$custom_cargo"

if [ "${SPAWN_GATE_SANDBOX-}" != 1 ] \
  && case "$scratch" in /tmp | /tmp/*) false ;; *) true ;; esac \
  && bwrap --ro-bind / / --dev /dev --proc /proc --die-with-parent --new-session -- true >/dev/null 2>&1; then
  sbx_sentinel=/var/tmp/spawn-sandbox-sentinel-$$
  if printf 'sentinel\n' >"$sbx_sentinel" 2>/dev/null; then
    sbx_rc=0
    (
      cd "$scratch" && HOME="$fake_home" TMPDIR="$scratch/tmp" \
        bash -c '. "$1/scripts/sandbox.sh"; sandbox_run "$2" sh -c "if cat \"$3\" >/dev/null 2>&1; then exit 1; fi; if [ -e /run/keep ]; then exit 1; fi; if ls -A /run 2>/dev/null | grep -qv \"^user\$\"; then exit 1; fi"' \
        _ "$repo" "$scratch/sandbox-work" "$sbx_sentinel"
    ) >/dev/null 2>&1 || sbx_rc=$?
    check "sandbox_run hides /var/tmp sentinel and /run entries" [ "$sbx_rc" -eq 0 ]
    rm -f -- "$sbx_sentinel"
    sbx_sentinel=""
  fi
  sbx_tmp_sentinel=/tmp/spawn-fetch-sandbox-sentinel-$$
  if printf 'sentinel\n' >"$sbx_tmp_sentinel" 2>/dev/null; then
    cat >"$scratch/sandbox-work/fetch-check.sh" <<'EOF'
[ -d "$CARGO_HOME/work" ] || exit 1
if cat "$1" >/dev/null 2>&1; then exit 1; fi
if [ -n "$(ls -A /tmp 2>/dev/null)" ]; then exit 1; fi
EOF
    sbx_fetch_rc=0
    (
      cd "$scratch" && HOME="$fake_home" TMPDIR="$scratch/tmp" CARGO_HOME="$scratch/cargo-home" \
        bash -c '. "$1/scripts/sandbox.sh"; sandbox_fetch "$2" sh "$2/fetch-check.sh" "$3"' \
        _ "$repo" "$scratch/sandbox-work" "$sbx_tmp_sentinel"
    ) >/dev/null 2>&1 || sbx_fetch_rc=$?
    check "sandbox_fetch hides host /tmp entries and keeps fetch workdir" [ "$sbx_fetch_rc" -eq 0 ]
    rm -f -- "$sbx_tmp_sentinel"
  fi
fi

# ---------------------------------------------------------------------------
# Optional live-PG E2E guard checks (when test-database.url & web/node_modules exist)
# ---------------------------------------------------------------------------
test_url_file=${SPAWN_DEPLOY_TEST_URL_FILE:-$real_home/.config/spawn/test-database.url}
if [ "${SPAWN_TEST_DEPLOY_OFFLINE_ONLY-}" = 1 ] || [ ! -f "$test_url_file" ] || [ ! -d "$repo/web/node_modules" ] || ! git -C "$repo" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  echo "skip: full PG/build E2E deploy suite (need git checkout, $test_url_file and $repo/web/node_modules)"
  finish_suite "test-deploy"
  exit $?
fi

test_url=$(cat "$test_url_file")
case $test_url in *:15433/*) die "test URL names live port 15433" ;; esac
db=spawn_deploy_test_$$; live_url=${test_url%/*}/$db
with_db "$test_url" psql -XAtq -v ON_ERROR_STOP=1 -c "CREATE DATABASE $db" >/dev/null
missions=$live/missions/spawn.git
mkdir -p "$live/bin" "$live/backups" "$scratch/tmp" "$scratch/fakebin"
printf "SPAWN_DATABASE_URL='%s'\nSPAWN_DEPLOY_TEST_PLAIN=plain-value\n" "$live_url" >"$live/spawn.env"
chmod 600 "$live/spawn.env"
mk_exec "$live/bin/spawn" '#!/bin/sh
case "$1" in mission) echo "{\"missions\":0}" ;; esac'
export SYSTEMCTL_LOG=$scratch/systemctl.log; : >"$SYSTEMCTL_LOG"
mk_exec "$scratch/fakebin/systemctl" '#!/bin/sh
echo "$*" >>"$SYSTEMCTL_LOG"'

checkout=$scratch/checkout
git clone -q --shared --no-checkout "$repo" "$checkout"
git -C "$checkout" checkout -q --detach "$(git -C "$repo" rev-parse HEAD)"
head=$(git -C "$checkout" rev-parse HEAD); base=$(git -C "$checkout" rev-parse HEAD~1)
ln -s "$(readlink -f "$repo/web/node_modules")" "$checkout/web/node_modules"
git init -q --bare -b main "$missions"
git -C "$checkout" push -q "$missions" "$base:refs/heads/main"
verdict=$scratch/verdict.json
jq -n --arg c "$head" --arg b "$base" '{verdict: "accepted", candidate: $c, base: $b}' >"$verdict"

run_deploy() {
  rc=0
  (cd "$checkout" && env SPAWN_LIVE="$live" TMPDIR="$scratch/tmp" PATH="$scratch/fakebin:$PATH" "$@" \
    bash "${TEST_DEPLOY_SCRIPT:-deploy/deploy.sh}" "$verdict") >"$scratch/deploy.out" 2>&1 || rc=$?
}

# Disk guard
run_deploy SPAWN_DEPLOY_MIN_FREE_GB=1000000
check "disk guard refused" [ "$rc" -ne 0 ]
assert_grep "disk guard reports free/needed" "GB free, the deploy needs 1000000" "$scratch/deploy.out"

# Deploy lock
flock -o "$live/deploy.lock" sleep 30 &
lpid=$!; sleep 0.2
run_deploy; kill "$lpid" 2>/dev/null || true; wait "$lpid" 2>/dev/null || true
check "deploy lock refused concurrent run" [ "$rc" -ne 0 ]

# spawn.env syntax guard (export, CR, unquoted space, $ in double quotes)
cp "$live/spawn.env" "$scratch/spawn.env.good"
for bad_env in "export FOO=bar" $'FOO=bar\r' "FOO=a b" 'FOO="$BAR"'; do
  printf '%s\n' "$bad_env" >>"$live/spawn.env"
  run_deploy
  check "bad spawn.env line refused" [ "$rc" -ne 0 ]
  cp "$scratch/spawn.env.good" "$live/spawn.env"
done

finish_suite "test-deploy"
