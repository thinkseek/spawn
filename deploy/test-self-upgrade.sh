#!/usr/bin/env bash
# Offline zero-side-effect tests for deploy/self-upgrade.sh,
# deploy/upgrade-watchdog.sh, and deploy/systemd/spawn-upgrade-watchdog.*.
#
# Covers:
#   (a) Fail-closed SHA256SUMS + layout + permission refusal before symlink touch
#   (b) Control-plane upgrade with web.tar.gz permission normalization,
#       pre-backup hook, init-db, sequential gateway -> serve restart, secret
#       redaction, and manual --rollback
#   (c) Control-plane canary probe failure (HTTP 503 & NRestarts>0) auto-rollback
#   (d) Worker-node Epoch Drain (`spawn integrate --drain`), detached `spawn-hc`
#       process survival across upgrade & rollback
#   (e) Independent external `upgrade-watchdog.sh` health probe failure
#       threshold, rollback without calling `bin/spawn`, recovery reset,
#       window expiry, and anti-loop debounce
#   (f) R1: Honest `init-db` contract + `--db-blind` hard refusal on
#       spawn-loop.service, pass on spawn-node.service, and ExecStartPre init-db
#       auto-rollback on fleet worker
#   (g) R2 + #8: `web.tar.gz` symlinks (abs/rel/root), hardlinks, setuid/setgid
#       modes, and pre-existing unlisted `web/dist` coexistence refusals
#   (h) R3: First-upgrade snapshot (`pre-upgrade-<ts>`) from legacy non-symlink
#       live bin/* + web/ layout with auto-rollback and manual --rollback
#   (i) #1: Watchdog coexistence with `deploy.sh install_build` (`superseded`)
#   (j) #2: Worker crash-loop detection inside `--worker-settle-secs` window
#   (k) #3 & #6: Active-only unit filtering + fail-closed on 0 active units + honest 0-unit status
#   (l) #4: Full secret redaction across state, audit, stdout, stderr, and captured hook/init-db output
#   (m) #5: Flock FD closed before running hooks (background child never wedges lock)
#   (n) R4: Owner clean-stop vs crash distinction in watchdog and manual --rollback
#   (t) #623 update_id lifecycle (Pending -> TrialPrepared -> Committed |
#       RolledBack, kept by the watchdog), self-hosted transient-unit handoff
#   (u) #606 body_min_rate guard on the upgrade chain's downloads
#   (p) The first rollback across socket activation's units: spawn-serve,
#       spawn-node-gateway and spawn-core stay Type=simple (NotifyAccess=main),
#       so manual --rollback and the watchdog's rollback to a release that
#       never says READY=1 restart cleanly

set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
upgrade_sh=$repo/deploy/self-upgrade.sh
watchdog_sh=$repo/deploy/upgrade-watchdog.sh
unit_service=$repo/deploy/systemd/spawn-upgrade-watchdog.service
unit_timer=$repo/deploy/systemd/spawn-upgrade-watchdog.timer

# Hermetic opt-in: the Feature Map contract gate and the watchdog truth tick
# are strictly opt-in via flags/env. Strip any ambient values so the legacy
# scenarios below (which never pass the new flags) stay deterministic and
# 100% compatible; the new (q)/(r) scenarios set their own explicitly.
unset SPAWN_UPGRADE_VERIFY_FEATURE_CONTRACT SPAWN_SERVE_TOKEN_FILE SPAWN_SERVE_TOKEN \
  SPAWN_WATCHDOG_TRUTH_URL SPAWN_WATCHDOG_SERVE_TOKEN_FILE

failures=0
passed=0
pass() {
  printf 'ok   %s\n' "$*"
  passed=$((passed + 1))
}
fail() {
  printf 'FAIL %s\n' "$*"
  failures=$((failures + 1))
}
check() {
  local what=$1
  shift
  if "$@"; then
    pass "$what"
  else
    fail "$what"
  fi
}
jq_ok() {
  jq -e "$1" "$2" >/dev/null
}

real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/spawn-self-upgrade-test.XXXXXX")
hc_pid=""
bg_hook_pid=""
cleanup() {
  local pid
  for pid in "${hc_pid-}" "${bg_hook_pid-}"; do
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  chmod -R u+rwX "$scratch" 2>/dev/null || true
  rm -rf -- "$scratch"
}
trap cleanup EXIT

fake_home=$scratch/home
mkdir -p "$fake_home/.local/bin"
export HOME="$fake_home"

# Guard: HOME must stay strictly inside scratch, never real_home.
[ "$(readlink -f -- "$HOME")" != "$(readlink -f -- "$real_home")" ] || {
  echo "test-self-upgrade: HOME leaked to real home" >&2
  exit 2
}

mock_bin=$scratch/mocks
mkdir -p "$mock_bin"

cat >"$mock_bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
state_dir=${MOCK_SYSCTL_STATE:?}
log_file=${MOCK_EVENTS_LOG:?}
job_mode=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --user) shift ;;
    --job-mode=*) job_mode=${1#--job-mode=}; shift ;;
    --job-mode) job_mode=${2-}; shift 2 ;;
    *) break ;;
  esac
done
cmd=${1-}
shift || true

# As systemctl: a name without a unit-type suffix is a service.
norm() {
  case $1 in
  *.service | *.socket | *.path | *.timer | *.target) printf '%s\n' "$1" ;;
  *) printf '%s.service\n' "$1" ;;
  esac
}

# A socket or path unit is not installed unless a scenario says so
# (loadstate.<unit>).
load_state() {
  if [ -f "$state_dir/loadstate.$1" ]; then
    cat "$state_dir/loadstate.$1"
  elif [ "${1%.socket}" != "$1" ] || [ "${1%.path}" != "$1" ]; then
    echo not-found
  else
    echo loaded
  fi
}

unit_is_loaded_and_active() {
  local unit=$1
  case $(load_state "$unit") in not-found | masked) return 1 ;; esac
  if [ -f "$state_dir/activestate.$unit" ] && [ "$(cat "$state_dir/activestate.$unit")" != "active" ]; then
    return 1
  fi
  if [ -f "$state_dir/active.$unit" ] && [ "$(cat "$state_dir/active.$unit")" != "active" ]; then
    return 1
  fi
  return 0
}

activate_unit() {
  local action=$1 unit=$2 sock=""
  if [ -f "$state_dir/fail_restart.$unit" ]; then
    return 1
  fi
  # `needs_bin.<unit>` names the binary the unit runs: with no such link in
  # $MOCK_RSI_DIR/bin (a release without it), the start fails.
  if [ -f "$state_dir/needs_bin.$unit" ] && [ -n "${MOCK_RSI_DIR-}" ] &&
    [ ! -e "$MOCK_RSI_DIR/bin/$(cat "$state_dir/needs_bin.$unit")" ]; then
    printf 'systemctl:no-binary:%s\n' "$unit" >>"$log_file"
    return 1
  fi
  # As a release older than socket activation (its release holds
  # `no_listen_fds`): it binds its listener itself, and fails to while the
  # unit's socket unit holds it ("Address already in use").
  case $unit in spawn-serve.service | spawn-node-gateway.service | spawn-core.service) sock=${unit%.service}.socket ;; esac
  if [ -n "$sock" ] && [ -n "${MOCK_RSI_DIR-}" ] && [ -e "$MOCK_RSI_DIR/current/no_listen_fds" ] &&
    unit_is_loaded_and_active "$sock"; then
    printf 'systemctl:addr-in-use:%s\n' "$unit" >>"$log_file"
    echo "failed" >"$state_dir/activestate.$unit"
    echo "failed" >"$state_dir/substate.$unit"
    echo "exit-code" >"$state_dir/result.$unit"
    return 1
  fi
  # As systemd: a Type=notify unit (installed in MOCK_UNIT_DIR) whose binary
  # never says READY=1 (its release holds `no_sd_notify`) times out starting.
  if [ -n "${MOCK_UNIT_DIR-}" ] && [ -f "$MOCK_UNIT_DIR/$unit" ] && grep -qx 'Type=notify' "$MOCK_UNIT_DIR/$unit" &&
    [ -n "${MOCK_RSI_DIR-}" ] && [ -e "$MOCK_RSI_DIR/current/no_sd_notify" ]; then
    printf 'systemctl:ready-timeout:%s\n' "$unit" >>"$log_file"
    echo "failed" >"$state_dir/activestate.$unit"
    echo "failed" >"$state_dir/substate.$unit"
    echo "timeout" >"$state_dir/result.$unit"
    return 1
  fi
  if [ -f "$state_dir/execstartpre.$unit" ]; then
    local pre_cmd
    pre_cmd=$(cat "$state_dir/execstartpre.$unit")
    pre_cmd=${pre_cmd//%h/$HOME}
    if [ -n "$pre_cmd" ]; then
      if ! bash -c "$pre_cmd"; then
        echo "failed" >"$state_dir/activestate.$unit"
        echo "failed" >"$state_dir/substate.$unit"
        echo "exit-code" >"$state_dir/result.$unit"
        echo 1 >"$state_dir/nrestarts.$unit"
        return 1
      fi
    fi
  fi
  if [ -n "${MOCK_RSI_DIR-}" ] && [ -L "$MOCK_RSI_DIR/current" ]; then
    readlink -- "$MOCK_RSI_DIR/current" >"$state_dir/unitver.$unit"
  fi
  echo "active" >"$state_dir/active.$unit"
  echo "active" >"$state_dir/activestate.$unit"
  echo "running" >"$state_dir/substate.$unit"
  echo "success" >"$state_dir/result.$unit"
  echo 0 >"$state_dir/pollcount.$unit"

  local cur_tag="" bad_tag=""
  if [ -f "$state_dir/unitver.$unit" ]; then
    cur_tag=$(basename "$(cat "$state_dir/unitver.$unit")")
  fi
  if [ "$action" = "restart" ] && [ -f "$state_dir/bump_nrestarts_on.$unit" ]; then
    bad_tag=$(cat "$state_dir/bump_nrestarts_on.$unit")
    if [ "$cur_tag" = "$bad_tag" ]; then
      echo 2 >"$state_dir/nrestarts.$unit"
    else
      echo 0 >"$state_dir/nrestarts.$unit"
    fi
  else
    echo 0 >"$state_dir/nrestarts.$unit"
  fi
  if [ "$action" = "restart" ] && [ -f "$state_dir/crash_after_polls_on.$unit" ]; then
    bad_tag=$(cat "$state_dir/crash_after_polls_on.$unit")
    if [ "$cur_tag" = "$bad_tag" ]; then
      cat "$state_dir/crash_after_polls_limit.$unit" >"$state_dir/crash_after_polls.$unit"
    else
      rm -f "$state_dir/crash_after_polls.$unit"
    fi
  fi
  return 0
}

maybe_trigger_crash_poll() {
  local unit=$1
  if [ -f "$state_dir/crash_after_polls.$unit" ]; then
    local limit cnt=0
    limit=$(cat "$state_dir/crash_after_polls.$unit")
    if [ -f "$state_dir/pollcount.$unit" ]; then
      cnt=$(cat "$state_dir/pollcount.$unit")
    fi
    cnt=$((cnt + 1))
    echo "$cnt" >"$state_dir/pollcount.$unit"
    if [ "$cnt" -ge "$limit" ]; then
      echo "activating" >"$state_dir/activestate.$unit"
      echo "auto-restart" >"$state_dir/substate.$unit"
      echo "exit-code" >"$state_dir/result.$unit"
      echo "1" >"$state_dir/nrestarts.$unit"
    fi
  fi
}

case "$cmd" in
  show)
    prop="" unit=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        -p) prop=$2; shift 2 ;;
        --value) shift ;;
        *) unit=$(norm "$1"); shift ;;
      esac
    done
    # `fail_show.<unit>`: the query fails (the bus times out, say), no
    # output.
    [ ! -f "$state_dir/fail_show.$unit" ] || exit 1
    case "$prop" in
      ActiveState)
        maybe_trigger_crash_poll "$unit"
        if [ -f "$state_dir/activestate.$unit" ]; then
          cat "$state_dir/activestate.$unit"
        elif unit_is_loaded_and_active "$unit"; then
          echo "active"
        else
          echo "inactive"
        fi
        ;;
      SubState)
        if [ -f "$state_dir/substate.$unit" ]; then
          cat "$state_dir/substate.$unit"
        elif unit_is_loaded_and_active "$unit"; then
          echo "running"
        else
          echo "dead"
        fi
        ;;
      Result)
        if [ -f "$state_dir/result.$unit" ]; then
          cat "$state_dir/result.$unit"
        else
          echo "success"
        fi
        ;;
      NRestarts)
        if [ -f "$state_dir/nrestarts.$unit" ]; then
          cat "$state_dir/nrestarts.$unit"
        else
          echo 0
        fi
        ;;
      LoadState) load_state "$unit" ;;
      ExecStartPre)
        if [ -f "$state_dir/execstartpre.$unit" ]; then
          cat "$state_dir/execstartpre.$unit"
        else
          echo ""
        fi
        ;;
      FragmentPath)
        if [ -f "$state_dir/fragmentpath.$unit" ]; then
          cat "$state_dir/fragmentpath.$unit"
        else
          echo ""
        fi
        ;;
      ControlGroup)
        if [ -f "$state_dir/controlgroup.$unit" ]; then
          cat "$state_dir/controlgroup.$unit"
        else
          echo ""
        fi
        ;;
      DropInPaths)
        if [ -f "$state_dir/dropinpaths.$unit" ]; then
          cat "$state_dir/dropinpaths.$unit"
        else
          echo ""
        fi
        ;;
      *) echo "" ;;
    esac
    ;;
  is-active)
    [ "${1-}" = "--quiet" ] && shift || true
    unit=$(norm "${1-}")
    unit_is_loaded_and_active "$unit"
    ;;
  stop)
    # Every unit named, in one call (logged as one line); one named in
    # `fail_stop.<unit>` fails the whole call, and nothing stops.
    units=()
    for unit in "$@"; do units+=("$(norm "$unit")"); done
    set -- "${units[@]}"
    printf 'systemctl:stop:%s\n' "$*" >>"$log_file"
    # `kill_run_on_stop.<unit>` (once): SIGKILL to this process group, the
    # run that asked (started under setsid), before anything stops.
    for unit in "$@"; do
      if [ -f "$state_dir/kill_run_on_stop.$unit" ]; then
        rm -f "$state_dir/kill_run_on_stop.$unit"
        kill -KILL 0
      fi
    done
    # `fail_show_after_stop.<unit>` (once): from this stop on, that unit's
    # queries fail (`fail_show.<unit>`).
    for unit in "$@"; do
      if [ -f "$state_dir/fail_show_after_stop.$unit" ]; then
        rm -f "$state_dir/fail_show_after_stop.$unit"
        : >"$state_dir/fail_show.$unit"
      fi
    done
    for unit in "$@"; do
      [ ! -f "$state_dir/fail_stop.$unit" ] || exit 1
    done
    # `partial_stop_fail.<unit>`: every other unit named stops, that one
    # does not, and the call fails.
    partial=""
    for unit in "$@"; do
      [ ! -f "$state_dir/partial_stop_fail.$unit" ] || partial=$unit
    done
    for unit in "$@"; do
      [ "$unit" != "$partial" ] || continue
      echo "inactive" >"$state_dir/active.$unit"
      echo "inactive" >"$state_dir/activestate.$unit"
      echo "dead" >"$state_dir/substate.$unit"
      echo "success" >"$state_dir/result.$unit"
      echo 0 >"$state_dir/nrestarts.$unit"
      rm -f "$state_dir/crash_after_polls.$unit"
    done
    [ -z "$partial" ] || exit 1
    ;;
  restart | start)
    unit=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --job-mode=*) job_mode=${1#--job-mode=}; shift ;;
        --job-mode) job_mode=${2-}; shift 2 ;;
        *) unit=$(norm "$1"); shift ;;
      esac
    done
    printf 'systemctl:%s:%s\n' "$cmd" "$unit" >>"$log_file"
    # `kill_run_on_restart.<unit>` (once): SIGKILL to this process group,
    # the run that asked (started under setsid), before the restart.
    if [ -f "$state_dir/kill_run_on_restart.$unit" ]; then
      rm -f "$state_dir/kill_run_on_restart.$unit"
      kill -KILL 0
    fi
    # As systemd: Wants=<its socket> starts an installed socket unit with
    # the unit, unless --job-mode=ignore-requirements is passed.
    case $unit in spawn-serve.service | spawn-node-gateway.service | spawn-core.service)
      sock=${unit%.service}.socket
      if [ "$job_mode" != "ignore-requirements" ] && [ "$(load_state "$sock")" = loaded ] && ! unit_is_loaded_and_active "$sock"; then
        printf 'systemctl:wants-start:%s\n' "$sock" >>"$log_file"
        echo "active" >"$state_dir/activestate.$sock"
        echo "active" >"$state_dir/active.$sock"
      fi
      ;;
    esac
    activate_unit "$cmd" "$unit" || exit 1
    # Simulate real systemd Wants=spawn-loop.service on spawn-integrate.service unless --job-mode=ignore-requirements is passed.
    if [ "$unit" = "spawn-integrate.service" ] && [ "$job_mode" != "ignore-requirements" ]; then
      if [ ! -f "$state_dir/loadstate.spawn-loop.service" ] || [ "$(cat "$state_dir/loadstate.spawn-loop.service")" != "not-found" ]; then
        if ! unit_is_loaded_and_active "spawn-loop.service"; then
          printf 'systemctl:wants-start:%s\n' "spawn-loop.service" >>"$log_file"
          activate_unit "start" "spawn-loop.service" || true
        fi
      fi
    fi
    ;;
  mock-credential-written)
    # Keep writes <service>'s credential: its watcher, while active, starts
    # the service in an ordinary job, which starts an installed socket unit
    # with it (Wants=).
    unit=$(norm "${1-}")
    path=${unit%.service}.path sock=${unit%.service}.socket
    printf 'systemctl:credential-written:%s\n' "$unit" >>"$log_file"
    if unit_is_loaded_and_active "$path"; then
      printf 'systemctl:path-start:%s\n' "$unit" >>"$log_file"
      if [ "$(load_state "$sock")" = loaded ] && ! unit_is_loaded_and_active "$sock"; then
        printf 'systemctl:wants-start:%s\n' "$sock" >>"$log_file"
        echo "active" >"$state_dir/activestate.$sock"
        echo "active" >"$state_dir/active.$sock"
      fi
    fi
    ;;
  *)
    printf 'systemctl:%s:%s\n' "$cmd" "$*" >>"$log_file"
    ;;
esac
EOF
chmod 755 "$mock_bin/systemctl"

cat >"$mock_bin/curl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
state_dir=${MOCK_SYSCTL_STATE:?}
log_file=${MOCK_EVENTS_LOG:?}
argv_log=${MOCK_CURL_ARGV_LOG:-}
url=""
out_file=""
# The URL is always the last argument the real probes pass; keep that exact
# convention for the `curl:<url>` event lines the older scenarios assert on.
for arg in "$@"; do
  url=$arg
done
# Record every argv element for token-safety assertions: a bearer token must
# travel via `curl -K -` stdin config and therefore never appear here.
if [ -n "$argv_log" ]; then
  printf '%s\n' "$*" >>"$argv_log"
fi
# Parse `-o/--output <file>` so feature probes receive their JSON body in a
# file exactly like real curl's `-o`; the HTTP code is printed to stdout as
# the `-w '%{http_code}'` stand-in.
prev=""
for arg in "$@"; do
  if [ "$prev" = "-o" ] || [ "$prev" = "--output" ]; then
    out_file=$arg
    prev=""
    continue
  fi
  case "$arg" in
    -o | --output) prev=$arg ;;
    -o*) out_file=${arg#-o} ;;
  esac
done
printf 'curl:%s\n' "$url" >>"$log_file"

# The head the live serve would bind to: the release the restarted serve's
# unit currently points at (the mock systemctl records the current symlink
# target per unit), read from that release's feature-landings.json.
mock_active_tag() {
  if [ -n "${MOCK_RSI_DIR:-}" ] && [ -f "$state_dir/unitver.spawn-serve.service" ]; then
    basename "$(cat "$state_dir/unitver.spawn-serve.service")" 2>/dev/null || true
  fi
}
mock_good_head() {
  local tag h
  tag=$(mock_active_tag)
  if [ -n "$tag" ] && [ -f "${MOCK_RSI_DIR:-}/releases/$tag/feature-landings.json" ]; then
    h=$(jq -r '.head // empty' "$MOCK_RSI_DIR/releases/$tag/feature-landings.json" 2>/dev/null || true)
    if [[ "$h" =~ ^[0-9a-f]{40}$ ]]; then printf '%s' "$h"; return 0; fi
  fi
  printf '0000000000000000000000000000000000000000'
}
# Feature contract scenario knobs (all optional):
#   feature_bad_mode        ok|server_head_only|server_head_mismatch|
#                           main_head_mismatch|bad_single_truth_counts|
#                           truth_head_mismatch|purity_dirty|features_503|
#                           truth_503|bad_json
#   feature_bad_on_unitver   only apply the bad mode while spawn-serve's
#                           recorded unit version basename equals this tag
#                           (so the post-rollback probe on the prev tag is good).
feature_mode() {
  local mode=ok cur_tag bad_tag
  [ -f "$state_dir/feature_bad_mode" ] && mode=$(cat "$state_dir/feature_bad_mode")
  if [ -f "$state_dir/feature_bad_on_unitver" ] && [ -f "$state_dir/unitver.spawn-serve.service" ]; then
    cur_tag=$(mock_active_tag)
    bad_tag=$(cat "$state_dir/feature_bad_on_unitver")
    [ "$cur_tag" = "$bad_tag" ] || mode=ok
  fi
  printf '%s' "$mode"
}

code=200
body=""
case "$url" in
  *"/api/features/truth"*)
    mode=$(feature_mode)
    head=$(mock_good_head)
    case "$mode" in
      truth_503)
        code=503
        body='{"error":"mock snapshot truth unavailable","code":"snapshot_truth_unavailable"}'
        ;;
      truth_head_mismatch)
        body=$(jq -cn --arg h "1111111111111111111111111111111111111111" \
          '{schema_version:1,snapshot_head:$h,registry_sha256:"00",purity:{schema_version:1,clean:true,counts:{},findings:[]}}')
        ;;
      purity_dirty)
        body=$(jq -cn --arg h "$head" \
          '{schema_version:1,snapshot_head:$h,registry_sha256:"00",purity:{schema_version:1,clean:false,counts:{error:1},findings:[{code:"ghost"}]}}')
        ;;
      bad_json)
        body='{"snapshot_head":'
        ;;
      *)
        body=$(jq -cn --arg h "$head" \
          '{schema_version:1,snapshot_head:$h,registry_sha256:"00",purity:{schema_version:1,clean:true,counts:{},findings:[]}}')
        ;;
    esac
    ;;
  *"/api/features"*)
    mode=$(feature_mode)
    head=$(mock_good_head)
    case "$mode" in
      features_503)
        code=503
        body='{"error":"mock feature map unavailable"}'
        ;;
      server_head_only)
        body=$(jq -cn --arg h "$head" \
          '{generated_at_ms:1,server_build_head:$h,live_anchor:{head:$h,ok:true},missions:[]}')
        ;;
      server_head_mismatch)
        body=$(jq -cn --arg h "2222222222222222222222222222222222222222" --arg good "$head" \
          '{generated_at_ms:1,server_build_head:$h,live_anchor:{head:$good,ok:true},missions:[]}')
        ;;
      main_head_mismatch)
        body=$(jq -cn --arg h "2222222222222222222222222222222222222222" --arg good "$head" \
          '{generated_at_ms:1,live_anchor:{head:$good,ok:true},main_landings:{state:"read",path:"/mock/feature-landings.json",head:$h,cards:3},missions:[]}')
        ;;
      bad_single_truth_counts)
        body=$(jq -cn --arg h "$head" \
          '{generated_at_ms:1,server_build_head:$h,live_anchor:{head:$h,ok:true},missions:[{id:1,graph:{single_truth_counts:{undefined:1,unproven:0,verified:0,live:0}}}]}')
        ;;
      bad_json)
        body='{"main_landings":'
        ;;
      *)
        body=$(jq -cn --arg h "$head" \
          '{generated_at_ms:1,server_build_head:$h,live_anchor:{head:$h,ok:true},main_landings:{state:"read",path:"/mock/feature-landings.json",head:$h,cards:12},missions:[{id:1,graph:{single_truth_counts:{undefined:1,unproven:0,verified:1,live:1,unverified_live_drift:0},single_truth_root_proof_hash:null}}]}')
        ;;
    esac
    ;;
  *":18096"*)
    if [ -f "$state_dir/gateway_code" ]; then
      code=$(cat "$state_dir/gateway_code")
    else
      code=404
    fi
    ;;
  *":8787"*)
    if [ -f "$state_dir/serve_code_by_unitver" ] && [ -f "$state_dir/unitver.spawn-serve.service" ]; then
      cur_tag=$(basename "$(cat "$state_dir/unitver.spawn-serve.service")")
      bad_tag=$(cat "$state_dir/serve_code_by_unitver")
      if [ "$cur_tag" = "$bad_tag" ]; then
        code=503
      else
        code=200
      fi
    elif [ -f "$state_dir/serve_code" ]; then
      code=$(cat "$state_dir/serve_code")
    else
      code=200
    fi
    ;;
esac
if [ -n "$out_file" ]; then
  printf '%s' "$body" >"$out_file"
elif [ -n "$body" ]; then
  printf '%s' "$body"
fi
printf '%s' "$code"
if [ "$code" = "000" ]; then
  exit 7
fi
EOF
chmod 755 "$mock_bin/curl"

make_release() {
  local rsi=$1 tag=$2 role_kind=$3 web_mode=${4:-dir} fail_initdb=${5:-0}
  local rdir="$rsi/releases/$tag"
  mkdir -p "$rdir"
  cat >"$rdir/spawn" <<EOF
#!/usr/bin/env bash
set -euo pipefail
echo "spawn:$tag:\$*" >>"\${MOCK_EVENTS_LOG:?}"
if [ "\${SPAWN_STUB_FORBID_CALL:-0}" = "1" ]; then
  echo "FORBIDDEN_BIN_SPAWN_CALL" >>"\${MOCK_EVENTS_LOG:?}"
  exit 99
fi
if [ "\${1-}" = "init-db" ] && [ "$fail_initdb" = "1" ]; then
  echo "init-db failed intentionally for $tag" >&2
  exit 1
fi
if [ "\${1-}" = "integrate" ] && [ "\${2-}" = "--drain" ]; then
  cur=\$(readlink -- "$rsi/current" || true)
  echo "drain_saw_current=\$cur" >>"\${MOCK_EVENTS_LOG:?}"
fi
exit 0
EOF
  chmod 755 "$rdir/spawn"

  cat >"$rdir/spawn-hc" <<EOF
#!/usr/bin/env bash
echo "hc:$tag"
EOF
  chmod 755 "$rdir/spawn-hc"

  if [ "$role_kind" = "control-plane" ] || [ "$role_kind" = "both" ]; then
    cat >"$rdir/spawn-node-gateway" <<EOF
#!/usr/bin/env bash
echo "gateway:$tag"
EOF
    chmod 755 "$rdir/spawn-node-gateway"
    if [ "$web_mode" = "dir" ]; then
      mkdir -p "$rdir/web/dist/assets"
      printf '<html>%s</html>\n' "$tag" >"$rdir/web/dist/index.html"
      printf 'console.log("%s");\n' "$tag" >"$rdir/web/dist/assets/app.js"
    elif [ "$web_mode" = "tar-restrictive" ]; then
      local pack_dir="$scratch/pack-$tag"
      rm -rf -- "$pack_dir"
      mkdir -p "$pack_dir/dist/locked"
      printf '<html>%s</html>\n' "$tag" >"$pack_dir/dist/index.html"
      printf 'body{}\n' >"$pack_dir/dist/locked/style.css"
      # Intentionally pack with 0600 file and 0500 dir to test chmod normalization.
      chmod 0600 "$pack_dir/dist/locked/style.css"
      chmod 0500 "$pack_dir/dist/locked"
      tar -czf "$rdir/web.tar.gz" -C "$pack_dir" dist
      chmod 0755 "$pack_dir/dist/locked"
      rm -rf -- "$pack_dir"
    fi
  fi

  if [ "$role_kind" = "worker-node" ] || [ "$role_kind" = "both" ]; then
    cat >"$rdir/spawn-node" <<EOF
#!/usr/bin/env bash
echo "node:$tag"
EOF
    chmod 755 "$rdir/spawn-node"
  fi

  (
    cd "$rdir"
    find . -maxdepth 4 -type f ! -name 'SHA256SUMS' | sed 's#^\./##' | LC_ALL=C sort |
      xargs sha256sum >SHA256SUMS
  )
}

rehash_release() {
  local rdir=$1
  (
    cd "$rdir"
    find . -maxdepth 4 -type f ! -name 'SHA256SUMS' | sed 's#^\./##' | LC_ALL=C sort |
      xargs sha256sum >SHA256SUMS
  )
}

seed_initial_v1() {
  local rsi=$1 role_kind=$2
  mkdir -p "$rsi/releases" "$rsi/bin"
  make_release "$rsi" "v1" "$role_kind" "dir"
  ln -s "releases/v1" "$rsi/current"
  ln -s "releases/v1" "$rsi/previous"
  for b in spawn spawn-node-gateway spawn-hc spawn-node; do
    if [ -x "$rsi/releases/v1/$b" ]; then
      ln -s "../current/$b" "$rsi/bin/$b"
    fi
  done
  if [ -d "$rsi/releases/v1/web/dist" ]; then
    ln -s "current/web/dist" "$rsi/web"
  fi
}

export MOCK_SYSCTL_STATE="$scratch/sysctl-state"
export MOCK_EVENTS_LOG="$scratch/events.log"
export MOCK_CURL_ARGV_LOG="$scratch/curl-argv.log"
mkdir -p "$MOCK_SYSCTL_STATE"
: >"$MOCK_CURL_ARGV_LOG"

# -----------------------------------------------------------------------------
# Scenario (a): SHA256SUMS tampering & fail-closed pre-switch checks
# -----------------------------------------------------------------------------
rsi_a="$scratch/rsi-a"
seed_initial_v1 "$rsi_a" "control-plane"
export MOCK_RSI_DIR="$rsi_a"

# Tampered binary checksum
make_release "$rsi_a" "v2-tamper-bin" "control-plane" "dir"
printf '#!/bin/sh\necho EVIL\n' >"$rsi_a/releases/v2-tamper-bin/spawn"
chmod 755 "$rsi_a/releases/v2-tamper-bin/spawn"
: >"$MOCK_EVENTS_LOG"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_a" --role control-plane --version v2-tamper-bin \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/a1.out" 2>&1 || rc=$?
check "(a1) tampered spawn exits 1 (got $rc)" [ "$rc" -eq 1 ]
check "(a1) current symlink stayed releases/v1" [ "$(readlink "$rsi_a/current")" = "releases/v1" ]
check "(a1) zero systemctl calls on refusal" [ ! -s "$MOCK_EVENTS_LOG" ]
check "(a1) upgrade-state.json untouched/absent" [ ! -e "$rsi_a/upgrade-state.json" ]

# Tampered nested web/dist file checksum
make_release "$rsi_a" "v2-tamper-web" "control-plane" "dir"
printf '<html>PWNED</html>\n' >"$rsi_a/releases/v2-tamper-web/web/dist/index.html"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_a" --role control-plane --version v2-tamper-web \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/a2.out" 2>&1 || rc=$?
check "(a2) tampered web/dist exits 1 (got $rc)" [ "$rc" -eq 1 ]
check "(a2) current symlink stayed releases/v1" [ "$(readlink "$rsi_a/current")" = "releases/v1" ]

# Missing binary checksum coverage
make_release "$rsi_a" "v2-missing-gw-sum" "control-plane" "dir"
grep -v 'spawn-node-gateway' "$rsi_a/releases/v2-missing-gw-sum/SHA256SUMS" >"$scratch/tmp.sums"
mv "$scratch/tmp.sums" "$rsi_a/releases/v2-missing-gw-sum/SHA256SUMS"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_a" --role control-plane --version v2-missing-gw-sum \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/a3.out" 2>&1 || rc=$?
check "(a3) missing spawn-node-gateway SHA256SUMS entry exits 1 (got $rc)" [ "$rc" -eq 1 ]

# Path traversal inside SHA256SUMS
make_release "$rsi_a" "v2-traversal" "control-plane" "dir"
printf 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  ../escape\n' >>"$rsi_a/releases/v2-traversal/SHA256SUMS"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_a" --role control-plane --version v2-traversal \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/a4.out" 2>&1 || rc=$?
check "(a4) SHA256SUMS path traversal rejected exits 1 (got $rc)" [ "$rc" -eq 1 ]

# Non-executable spawn binary
make_release "$rsi_a" "v2-noexec" "control-plane" "dir"
chmod 0644 "$rsi_a/releases/v2-noexec/spawn"
rehash_release "$rsi_a/releases/v2-noexec"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_a" --role control-plane --version v2-noexec \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/a5.out" 2>&1 || rc=$?
check "(a5) non-executable spawn rejected exits 1 (got $rc)" [ "$rc" -eq 1 ]

# Valid --dry-run succeeds without touching symlinks or systemctl
make_release "$rsi_a" "v2-dry" "control-plane" "dir"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_a" --role control-plane --version v2-dry --dry-run \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/a6.out" 2>&1 || rc=$?
check "(a6) --dry-run exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(a6) --dry-run leaves current at releases/v1" [ "$(readlink "$rsi_a/current")" = "releases/v1" ]
check "(a6) --dry-run leaves systemctl untouched" [ ! -s "$MOCK_EVENTS_LOG" ]

# Unlisted executable in release root must be rejected and never linked into bin/
make_release "$rsi_a" "v2-unlisted-bin" "control-plane" "dir"
printf '#!/usr/bin/env bash\necho EXTRA\n' >"$rsi_a/releases/v2-unlisted-bin/extra-tool"
chmod 755 "$rsi_a/releases/v2-unlisted-bin/extra-tool"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_a" --role control-plane --version v2-unlisted-bin \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/a7.out" 2>&1 || rc=$?
check "(a7) unlisted executable extra-tool rejected exits 1 (got $rc)" [ "$rc" -eq 1 ]
check "(a7) unlisted executable NEVER linked into bin/extra-tool" \
  bash -c '[ ! -e "$1/bin/extra-tool" ] && [ ! -L "$1/bin/extra-tool" ] && [ "$(readlink "$1/current")" = "releases/v1" ]' _ "$rsi_a"

# Defense in depth: even if an unlisted executable exists in previous release at rollback time,
# activate_release_links links strictly SHA256SUMS-verified binaries.
rsi_a_rb="$scratch/rsi-a-rb"
seed_initial_v1 "$rsi_a_rb" "control-plane"
make_release "$rsi_a_rb" "v2" "control-plane" "dir"
export MOCK_RSI_DIR="$rsi_a_rb"
rm -f "$MOCK_SYSCTL_STATE"/*
SPAWN_UPGRADE_NOW_EPOCH=100 \
  bash "$upgrade_sh" --rsi-dir "$rsi_a_rb" --role control-plane --version v2 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null
printf '#!/usr/bin/env bash\necho SNEAKY\n' >"$rsi_a_rb/releases/v1/sneaky-tool"
chmod 755 "$rsi_a_rb/releases/v1/sneaky-tool"
echo "v2" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
SPAWN_UPGRADE_NOW_EPOCH=110 \
  bash "$watchdog_sh" --rsi-dir "$rsi_a_rb" --failure-threshold 1 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null 2>&1
check "(a8) watchdog rollback to v1 NEVER links unlisted sneaky-tool into bin/" \
  bash -c '[ "$(readlink "$1/current")" = "releases/v1" ] && [ ! -e "$1/bin/sneaky-tool" ] && [ ! -L "$1/bin/sneaky-tool" ]' _ "$rsi_a_rb"

# -----------------------------------------------------------------------------
# Scenario (b): Control-plane happy path + web.tar.gz permissions + pre-backup + manual rollback
# -----------------------------------------------------------------------------
rsi_b="$scratch/rsi-b"
seed_initial_v1 "$rsi_b" "control-plane"
make_release "$rsi_b" "v2" "control-plane" "tar-restrictive"
export MOCK_RSI_DIR="$rsi_b"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "releases/v1" >"$MOCK_SYSCTL_STATE/unitver.spawn-serve.service"
echo "releases/v1" >"$MOCK_SYSCTL_STATE/unitver.spawn-node-gateway.service"
: >"$MOCK_EVENTS_LOG"

rc=0
SPAWN_UPGRADE_NOW_EPOCH=1000 \
SPAWN_UPGRADE_PRE_BACKUP_CMD="printf 'backup:current=%s\n' \"\$(readlink '$rsi_b/current')\" >>'$MOCK_EVENTS_LOG'" \
  bash "$upgrade_sh" --rsi-dir "$rsi_b" --role control-plane --version v2 \
  --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/b1.out" 2>&1 || rc=$?
check "(b) control-plane v1->v2 exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(b) current -> releases/v2" [ "$(readlink "$rsi_b/current")" = "releases/v2" ]
check "(b) previous -> releases/v1" [ "$(readlink "$rsi_b/previous")" = "releases/v1" ]
check "(b) bin/spawn -> ../current/spawn" [ "$(readlink "$rsi_b/bin/spawn")" = "../current/spawn" ]
check "(b) bin/spawn-node-gateway -> ../current/spawn-node-gateway" [ "$(readlink "$rsi_b/bin/spawn-node-gateway")" = "../current/spawn-node-gateway" ]
check "(b) web -> web-extracted/v2 and releases/v2 stays immutable (no releases/v2/web)" \
  bash -c '[ "$(readlink "$1/web")" = "web-extracted/v2" ] && [ ! -e "$1/releases/v2/web" ]' _ "$rsi_b"
check "(b) extracted 0500 dir normalized to writable 0755" [ "$(stat -c %a "$rsi_b/web-extracted/v2/locked")" = "755" ]
check "(b) extracted 0600 asset normalized to world-readable 0644" [ "$(stat -c %a "$rsi_b/web-extracted/v2/locked/style.css")" = "644" ]
check "(b) pre-backup ran while current was still releases/v1" grep -qx "backup:current=releases/v1" "$MOCK_EVENTS_LOG"
check "(b) init-db ran on new v2 binary" grep -qx "spawn:v2:init-db" "$MOCK_EVENTS_LOG"
check "(b) upgrade-state.json reports status=active current=v2 previous=v1" \
  jq_ok '.status == "active" and .role == "control-plane" and .current_version == "v2" and .previous_version == "v1" and .watch_window_until == 1600 and .consecutive_failures == 0 and (.units | length) == 2' "$rsi_b/upgrade-state.json"
check "(b) spawn-node-gateway restarted before spawn-serve" \
  bash -c 'awk "/^systemctl:restart:spawn-node-gateway\.service$/{g=NR} /^systemctl:restart:spawn-serve\.service$/{s=NR} END{exit !(g && s && g < s)}" "$1"' _ "$MOCK_EVENTS_LOG"

# Explicit --rollback with credential URL sanitization check
: >"$MOCK_EVENTS_LOG"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_b" --role control-plane --rollback \
  --reason "postgres://dbadmin:TOPSECRET_TOKEN_XYZ@db.internal:5432/spawn manual drill" \
  --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/b2.out" 2>&1 || rc=$?
check "(b) manual --rollback exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(b) manual --rollback restored current -> releases/v1" [ "$(readlink "$rsi_b/current")" = "releases/v1" ]
check "(b) manual --rollback sets status=rolled_back" \
  jq_ok '.status == "rolled_back" and .current_version == "v1" and .rolled_back_from == "v2"' "$rsi_b/upgrade-state.json"
check "(b) credential URL redacted in state, audit, and stdout/stderr" \
  bash -c '! grep -q "TOPSECRET_TOKEN_XYZ" "$1/upgrade-state.json" "$1/upgrade-audit.jsonl" "$2" && grep -q "<url>" "$1/upgrade-state.json"' _ "$rsi_b" "$scratch/b2.out"

# -----------------------------------------------------------------------------
# Scenario (c): Control-plane canary probe failure auto-rollback (HTTP 503 & NRestarts>0)
# -----------------------------------------------------------------------------
rm -f "$MOCK_SYSCTL_STATE"/*
bash "$upgrade_sh" --rsi-dir "$rsi_b" --role control-plane --version v2 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null

# c1: Serve returns HTTP 503 when running v3-bad-http
make_release "$rsi_b" "v3-bad-http" "control-plane" "dir"
echo "v3-bad-http" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
: >"$MOCK_EVENTS_LOG"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_b" --role control-plane --version v3-bad-http \
  --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/c1.out" 2>&1 || rc=$?
check "(c1) serve 503 probe failure triggers auto-rollback exit 3 (got $rc)" [ "$rc" -eq 3 ]
check "(c1) current rolled back to releases/v2" [ "$(readlink "$rsi_b/current")" = "releases/v2" ]
check "(c1) spawn-serve restarted back on releases/v2" [ "$(cat "$MOCK_SYSCTL_STATE/unitver.spawn-serve.service")" = "releases/v2" ]
check "(c1) spawn-node-gateway restarted back on releases/v2" [ "$(cat "$MOCK_SYSCTL_STATE/unitver.spawn-node-gateway.service")" = "releases/v2" ]
check "(c1) state status=rolled_back rolled_back_from=v3-bad-http" \
  jq_ok '.status == "rolled_back" and .current_version == "v2" and .rolled_back_from == "v3-bad-http"' "$rsi_b/upgrade-state.json"

# c2: NRestarts > 0 on spawn-serve triggers auto-rollback
rm -f "$MOCK_SYSCTL_STATE/serve_code_by_unitver"
make_release "$rsi_b" "v3-bad-restarts" "control-plane" "dir"
echo "v3-bad-restarts" >"$MOCK_SYSCTL_STATE/bump_nrestarts_on.spawn-serve.service"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_b" --role control-plane --version v3-bad-restarts \
  --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/c2.out" 2>&1 || rc=$?
check "(c2) NRestarts=2 triggers auto-rollback exit 3 (got $rc)" [ "$rc" -eq 3 ]
check "(c2) current rolled back to releases/v2" [ "$(readlink "$rsi_b/current")" = "releases/v2" ]
check "(c2) NRestarts reset to 0 after rollback restart" [ "$(cat "$MOCK_SYSCTL_STATE/nrestarts.spawn-serve.service")" = "0" ]

# -----------------------------------------------------------------------------
# Scenario (d): Worker-node Epoch Drain & spawn-hc PID survival
# -----------------------------------------------------------------------------
rsi_d="$scratch/rsi-d"
seed_initial_v1 "$rsi_d" "worker-node"
make_release "$rsi_d" "v2" "worker-node" "none"
make_release "$rsi_d" "v3-fail" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_d"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
: >"$MOCK_EVENTS_LOG"

setsid sleep 300 </dev/null >/dev/null 2>&1 &
hc_pid=$!
check "(d) simulated spawn-hc background PID $hc_pid is alive before upgrade" kill -0 "$hc_pid"

rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_d" --role worker-node --version v2 \
  --probe-retries 2 --probe-interval 0 --worker-settle-secs 1 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/d1.out" 2>&1 || rc=$?
check "(d) worker-node upgrade v1->v2 exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(d) drain ran before symlink switch (saw current=releases/v1)" grep -qx "drain_saw_current=releases/v1" "$MOCK_EVENTS_LOG"
check "(d) drain ran before spawn-loop restart" \
  bash -c 'awk "/^spawn:v1:integrate --drain$/{d=NR} /^systemctl:stop:spawn-integrate\.service$/{st=NR} /^systemctl:restart:spawn-loop\.service$/{l=NR} END{exit !(d && st && l && d < st && st < l)}" "$1"' _ "$MOCK_EVENTS_LOG"
check "(d) worker-node restarted loop, integrate, and node in order" \
  bash -c 'awk "/^systemctl:restart:spawn-loop\.service$/{a=NR} /^systemctl:restart:spawn-integrate\.service$/{b=NR} /^systemctl:restart:spawn-node\.service$/{c=NR} END{exit !(a && b && c && a < b && b < c)}" "$1"' _ "$MOCK_EVENTS_LOG"
check "(d) rollback-stopped-units cleaned up and integrate NRestarts=0" \
  bash -c '[ ! -e "$1/rollback-stopped-units" ] && [ "$(cat "$2/nrestarts.spawn-integrate.service")" = "0" ]' _ "$rsi_d" "$MOCK_SYSCTL_STATE"
check "(d) detached spawn-hc PID $hc_pid survived worker-node upgrade" kill -0 "$hc_pid"

# Inject probe failure during worker-node v3-fail -> verify rollback preserves spawn-hc PID too
: >"$MOCK_EVENTS_LOG"
echo "v3-fail" >"$MOCK_SYSCTL_STATE/bump_nrestarts_on.spawn-loop.service"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_d" --role worker-node --version v3-fail \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/d2.out" 2>&1 || rc=$?
check "(d2) worker-node failed probe triggers auto-rollback exit 3 (got $rc)" [ "$rc" -eq 3 ]
check "(d2) current rolled back to releases/v2" [ "$(readlink "$rsi_d/current")" = "releases/v2" ]
check "(d2) post-drain stop occurred AND rollback restarted spawn-integrate back to releases/v2 with NRestarts=0" \
  bash -c 'grep -qx "systemctl:stop:spawn-integrate.service" "$1" && grep -qx "systemctl:restart:spawn-integrate.service" "$1" && [ "$(cat "$2/activestate.spawn-integrate.service")" = "active" ] && [ "$(cat "$2/substate.spawn-integrate.service")" = "running" ] && [ "$(cat "$2/unitver.spawn-integrate.service")" = "releases/v2" ] && [ "$(cat "$2/nrestarts.spawn-integrate.service")" = "0" ] && [ ! -e "$3/rollback-stopped-units" ]' _ "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE" "$rsi_d"
check "(d2) detached spawn-hc PID $hc_pid STILL alive after worker rollback" kill -0 "$hc_pid"
kill "$hc_pid" 2>/dev/null || true
wait "$hc_pid" 2>/dev/null || true
hc_pid=""

# (d3) Worker-node drain simulating Restart=always NRestarts=1 bump during drain:
# stopping spawn-integrate.service post-drain resets NRestarts=0 cleanly before
# restart_units runs, matching unified mode.
rsi_d3="$scratch/rsi-d3"
seed_initial_v1 "$rsi_d3" "worker-node"
make_release "$rsi_d3" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_d3"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_DRAIN_CMD="printf 'hook:drain\n' >>'$MOCK_EVENTS_LOG'; echo 1 >'$MOCK_SYSCTL_STATE/nrestarts.spawn-integrate.service'" \
  bash "$upgrade_sh" --rsi-dir "$rsi_d3" --role worker-node --version v2 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/d3.out" 2>&1 || rc=$?
check "(d3) worker-node v1->v2 upgrade with post-drain stop exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(d3) strict order drain < stop(integrate) < loop < integrate < node" \
  bash -c 'awk "
    /^hook:drain$/ {d=NR}
    /^systemctl:stop:spawn-integrate\.service$/ {st=NR}
    /^systemctl:restart:spawn-loop\.service$/ {lp=NR}
    /^systemctl:restart:spawn-integrate\.service$/ {ig=NR}
    /^systemctl:restart:spawn-node\.service$/ {nd=NR}
    END {exit !(d && st && lp && ig && nd && d<st && st<lp && lp<ig && ig<nd)}
  " "$1"' _ "$MOCK_EVENTS_LOG"
check "(d3) integrate active/running with NRestarts=0 and no leftover rollback-stopped-units" \
  bash -c '[ "$(cat "$1/activestate.spawn-integrate.service")" = "active" ] && [ "$(cat "$1/substate.spawn-integrate.service")" = "running" ] && [ "$(cat "$1/nrestarts.spawn-integrate.service")" = "0" ] && [ ! -e "$2/rollback-stopped-units" ]' _ "$MOCK_SYSCTL_STATE" "$rsi_d3"

# -----------------------------------------------------------------------------
# Scenario (e): Watchdog threshold, reset, expiry, & debounce
# -----------------------------------------------------------------------------
rsi_e="$scratch/rsi-e"
seed_initial_v1 "$rsi_e" "control-plane"
make_release "$rsi_e" "v2" "control-plane" "dir"
export MOCK_RSI_DIR="$rsi_e"
rm -f "$MOCK_SYSCTL_STATE"/*

rc=0
SPAWN_UPGRADE_NOW_EPOCH=1000 \
  bash "$upgrade_sh" --rsi-dir "$rsi_e" --role control-plane --version v2 \
  --watch-window-secs 600 --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/e0.out" 2>&1 || rc=$?
check "(e) baseline v1->v2 active setup exits 0 (got $rc)" [ "$rc" -eq 0 ]

: >"$MOCK_EVENTS_LOG"
export SPAWN_STUB_FORBID_CALL=1

echo "503" >"$MOCK_SYSCTL_STATE/serve_code"
SPAWN_UPGRADE_NOW_EPOCH=1010 bash "$watchdog_sh" --rsi-dir "$rsi_e" --failure-threshold 3 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/e1.out" 2>&1
check "(e1) 1st failure increments consecutive_failures=1 without rollback" \
  jq_ok '.status == "active" and .consecutive_failures == 1 and .current_version == "v2"' "$rsi_e/upgrade-state.json"

echo "200" >"$MOCK_SYSCTL_STATE/serve_code"
SPAWN_UPGRADE_NOW_EPOCH=1015 bash "$watchdog_sh" --rsi-dir "$rsi_e" --failure-threshold 3 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/e2.out" 2>&1
check "(e2) healthy probe resets consecutive_failures=0" \
  jq_ok '.status == "active" and .consecutive_failures == 0 and .current_version == "v2"' "$rsi_e/upgrade-state.json"

echo "503" >"$MOCK_SYSCTL_STATE/serve_code"
SPAWN_UPGRADE_NOW_EPOCH=1700 bash "$watchdog_sh" --rsi-dir "$rsi_e" --failure-threshold 1 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/e-exp.out" 2>&1
check "(e3) expired watch window ignores probe failure (current stays v2)" \
  jq_ok '.status == "active" and .consecutive_failures == 0 and .current_version == "v2"' "$rsi_e/upgrade-state.json"

echo "v2" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
rm -f "$MOCK_SYSCTL_STATE/serve_code"
SPAWN_UPGRADE_NOW_EPOCH=1020 bash "$watchdog_sh" --rsi-dir "$rsi_e" --failure-threshold 3 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/e4a.out" 2>&1
SPAWN_UPGRADE_NOW_EPOCH=1050 bash "$watchdog_sh" --rsi-dir "$rsi_e" --failure-threshold 3 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/e4b.out" 2>&1
check "(e4) 2 consecutive failures stay active (consecutive_failures=2)" \
  jq_ok '.status == "active" and .consecutive_failures == 2 and .current_version == "v2"' "$rsi_e/upgrade-state.json"

SPAWN_UPGRADE_NOW_EPOCH=1080 bash "$watchdog_sh" --rsi-dir "$rsi_e" --failure-threshold 3 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/e4c.out" 2>&1
check "(e4) 3rd consecutive failure triggers watchdog rollback to v1" \
  jq_ok '.status == "rolled_back" and .current_version == "v1" and .rolled_back_from == "v2"' "$rsi_e/upgrade-state.json"
check "(e4) current -> releases/v1 after watchdog rollback" [ "$(readlink "$rsi_e/current")" = "releases/v1" ]
check "(e4) audit logs watchdog rolled_back event" \
  bash -c 'grep -q "\"actor\":\"watchdog\",\"event\":\"rolled_back\"" "$1/upgrade-audit.jsonl"' _ "$rsi_e"
check "(e4) watchdog NEVER invoked bin/spawn" bash -c '! grep -q "FORBIDDEN_BIN_SPAWN_CALL" "$1"' _ "$MOCK_EVENTS_LOG"

restart_count_before=$(grep -c '^systemctl:restart:' "$MOCK_EVENTS_LOG" || true)
echo "503" >"$MOCK_SYSCTL_STATE/serve_code"
SPAWN_UPGRADE_NOW_EPOCH=1110 bash "$watchdog_sh" --rsi-dir "$rsi_e" --failure-threshold 3 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/e5a.out" 2>&1
SPAWN_UPGRADE_NOW_EPOCH=1140 bash "$watchdog_sh" --rsi-dir "$rsi_e" --failure-threshold 3 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/e5b.out" 2>&1
restart_count_after=$(grep -c '^systemctl:restart:' "$MOCK_EVENTS_LOG" || true)
check "(e5) watchdog debounced after rollback (no extra restarts: $restart_count_before == $restart_count_after)" \
  [ "$restart_count_before" = "$restart_count_after" ]
unset SPAWN_STUB_FORBID_CALL

# -----------------------------------------------------------------------------
# Scenario (f) R1: Honest init-db contract + --db-blind hard check + ExecStartPre init-db
# -----------------------------------------------------------------------------
rsi_f="$scratch/rsi-f"
seed_initial_v1 "$rsi_f" "worker-node"
make_release "$rsi_f" "v2" "worker-node" "none" 0
make_release "$rsi_f" "v3-bad-initdb" "worker-node" "none" 1
export MOCK_RSI_DIR="$rsi_f"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "$rsi_f/bin/spawn init-db" >"$MOCK_SYSCTL_STATE/execstartpre.spawn-loop.service"
echo "$repo/deploy/systemd/spawn-loop.service" >"$MOCK_SYSCTL_STATE/fragmentpath.spawn-loop.service"
: >"$MOCK_EVENTS_LOG"

# f1: --db-blind rejects spawn-loop.service before any symlink switch or restart.
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_f" --role worker-node --db-blind --version v2 \
  --worker-settle-secs 1 --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/f1.out" 2>&1 || rc=$?
check "(f1) --db-blind refuses spawn-loop.service (ExecStartPre init-db) exit 1 (got $rc)" [ "$rc" -eq 1 ]
check "(f1) --db-blind left current -> releases/v1" [ "$(readlink "$rsi_f/current")" = "releases/v1" ]
check "(f1) --db-blind performed 0 systemctl restarts" bash -c '! grep -q "^systemctl:restart:" "$1"' _ "$MOCK_EVENTS_LOG"

# f2: --db-blind even detects init-db from unit FragmentPath alone (when ExecStartPre property is unset).
rm -f "$MOCK_SYSCTL_STATE/execstartpre.spawn-loop.service"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_f" --role worker-node --db-blind --version v2 \
  --worker-settle-secs 1 --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/f2.out" 2>&1 || rc=$?
check "(f2) --db-blind detects init-db via real spawn-loop.service FragmentPath exit 1 (got $rc)" [ "$rc" -eq 1 ]

# f3: Stateless DB-blind canary node (spawn-node.service alone) passes --db-blind cleanly.
: >"$MOCK_EVENTS_LOG"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_f" --role worker-node --db-blind --units spawn-node.service --version v2 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/f3.out" 2>&1 || rc=$?
check "(f3) --db-blind succeeds on spawn-node.service exit 0 (got $rc)" [ "$rc" -eq 0 ]
check "(f3) current -> releases/v2 after db-blind node upgrade" [ "$(readlink "$rsi_f/current")" = "releases/v2" ]

# f4: Restore spawn-loop ExecStartPre=init-db; v1 -> v2 runs v2 init-db cleanly and v3-bad-initdb auto-rolls back.
echo "$rsi_f/bin/spawn init-db" >"$MOCK_SYSCTL_STATE/execstartpre.spawn-loop.service"
: >"$MOCK_EVENTS_LOG"
bash "$upgrade_sh" --rsi-dir "$rsi_f" --role worker-node --version v2 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 \
  --pre-backup-cmd "echo worker_backup >>'$MOCK_EVENTS_LOG'" \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null 2>&1 || true
: >"$MOCK_EVENTS_LOG"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_f" --role worker-node --version v3-bad-initdb \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 \
  --pre-backup-cmd "echo worker_backup_before_bad_initdb >>'$MOCK_EVENTS_LOG'" \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/f4.out" 2>&1 || rc=$?
check "(f4) failing ExecStartPre init-db on v3-bad-initdb triggers worker rollback exit 3 (got $rc)" [ "$rc" -eq 3 ]
check "(f4) pre-backup ran on worker-node before bad init-db" grep -qx "worker_backup_before_bad_initdb" "$MOCK_EVENTS_LOG"
check "(f4) spawn:v3-bad-initdb:init-db executed via spawn-loop ExecStartPre" grep -qx "spawn:v3-bad-initdb:init-db" "$MOCK_EVENTS_LOG"
check "(f4) current rolled back to releases/v2 cleanly" [ "$(readlink "$rsi_f/current")" = "releases/v2" ]

# -----------------------------------------------------------------------------
# Scenario (g) R2 + #8: web.tar.gz symlinks, hardlinks, setuid/setgid, unlisted web/dist
# -----------------------------------------------------------------------------
rsi_g="$scratch/rsi-g"
seed_initial_v1 "$rsi_g" "control-plane"
export MOCK_RSI_DIR="$rsi_g"
rm -f "$MOCK_SYSCTL_STATE"/*

build_evil_tar_release() {
  local tag=$1 kind=$2
  make_release "$rsi_g" "$tag" "control-plane" "none"
  local rdir="$rsi_g/releases/$tag"
  python3 - "$rdir" "$kind" "$scratch/outside-secret.txt" <<'PY'
import io, os, sys, tarfile

rdir, kind, outside = sys.argv[1:4]
tar_path = os.path.join(rdir, "web.tar.gz")
with tarfile.open(tar_path, "w:gz") as tf:
    base = tarfile.TarInfo("dist/index.html")
    body = b"<html>ok</html>\n"
    base.size = len(body)
    base.mode = 0o644
    tf.addfile(base, io.BytesIO(body))

    if kind == "abs-sym":
        ti = tarfile.TarInfo("dist/leak.txt")
        ti.type = tarfile.SYMTYPE
        ti.linkname = outside
        tf.addfile(ti)
    elif kind == "rel-sym":
        ti = tarfile.TarInfo("dist/leak.txt")
        ti.type = tarfile.SYMTYPE
        ti.linkname = "../../../outside-secret.txt"
        tf.addfile(ti)
    elif kind == "root-sym":
        ti = tarfile.TarInfo("dist/root")
        ti.type = tarfile.SYMTYPE
        ti.linkname = "/"
        tf.addfile(ti)
    elif kind == "hardlink":
        ti = tarfile.TarInfo("dist/hard.html")
        ti.type = tarfile.LNKTYPE
        ti.linkname = "dist/index.html"
        tf.addfile(ti)
    elif kind == "suid":
        ti = tarfile.TarInfo("dist/suid.bin")
        payload = b"#!/bin/sh\necho suid\n"
        ti.size = len(payload)
        ti.mode = 0o4755
        tf.addfile(ti, io.BytesIO(payload))
    elif kind == "sgid":
        ti = tarfile.TarInfo("dist/sgid.bin")
        payload = b"#!/bin/sh\necho sgid\n"
        ti.size = len(payload)
        ti.mode = 0o2755
        tf.addfile(ti, io.BytesIO(payload))
PY
  rehash_release "$rdir"
}

printf 'OUTSIDE_SECRET\n' >"$scratch/outside-secret.txt"
for evil_case in abs-sym rel-sym root-sym hardlink suid sgid; do
  etag="v2-tar-$evil_case"
  build_evil_tar_release "$etag" "$evil_case"
  rc=0
  bash "$upgrade_sh" --rsi-dir "$rsi_g" --role control-plane --version "$etag" \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/g-$evil_case.out" 2>&1 || rc=$?
  check "(g) web.tar.gz rejects $evil_case pre-switch exit 1 (got $rc)" [ "$rc" -eq 1 ]
done

# Unlisted web/dist alongside listed web.tar.gz must be rejected
build_evil_tar_release "v2-unlisted-dir" "clean"
mkdir -p "$rsi_g/releases/v2-unlisted-dir/web/dist"
printf '<html>SMUGGLED</html>\n' >"$rsi_g/releases/v2-unlisted-dir/web/dist/index.html"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_g" --role control-plane --version "v2-unlisted-dir" \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/g-coexist.out" 2>&1 || rc=$?
check "(g) listed web.tar.gz + unlisted web/dist fails closed exit 1 (got $rc)" [ "$rc" -eq 1 ]
check "(g) all R2/#8 attacks left current at releases/v1" [ "$(readlink "$rsi_g/current")" = "releases/v1" ]

# -----------------------------------------------------------------------------
# Scenario (h) R3: Legacy non-symlink live layout adoption + rollback + manual --rollback
# -----------------------------------------------------------------------------
rsi_h="$scratch/rsi-h"
mkdir -p "$rsi_h/bin" "$rsi_h/web/assets"
for bin_name in spawn spawn-node-gateway spawn-hc; do
  cat >"$rsi_h/bin/$bin_name" <<EOF
#!/usr/bin/env bash
echo "legacy-$bin_name"
EOF
  chmod 755 "$rsi_h/bin/$bin_name"
done
printf '<html>LEGACY_V1_UI</html>\n' >"$rsi_h/web/index.html"
printf '/* legacy */\n' >"$rsi_h/web/assets/app.css"
make_release "$rsi_h" "v2-bad-503" "control-plane" "dir"
export MOCK_RSI_DIR="$rsi_h"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "v2-bad-503" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"

rc=0
SPAWN_UPGRADE_NOW_EPOCH=2000 \
  bash "$upgrade_sh" --rsi-dir "$rsi_h" --role control-plane --version v2-bad-503 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/h1.out" 2>&1 || rc=$?
check "(h1) legacy live host unhealthy v2 triggers rollback exit 3 (got $rc)" [ "$rc" -eq 3 ]
check "(h1) snapshot release pre-upgrade-* created and active as current" \
  bash -c 'tag=$(basename "$(readlink "$1/current")") && [[ "$tag" == pre-upgrade-* ]] && [ -x "$1/releases/$tag/spawn-hc" ] && [ -x "$1/releases/$tag/spawn-node-gateway" ]' _ "$rsi_h"
check "(h1) all 3 legacy binaries restored in bin/ after rollback" \
  bash -c '[ "$("$1/bin/spawn")" = "legacy-spawn" ] && [ "$("$1/bin/spawn-node-gateway")" = "legacy-spawn-node-gateway" ] && [ "$("$1/bin/spawn-hc")" = "legacy-spawn-hc" ]' _ "$rsi_h"
check "(h1) legacy web UI preserved through rollback" grep -q "LEGACY_V1_UI" "$rsi_h/web/index.html"

# Legacy healthy upgrade -> manual --rollback restores pre-upgrade-* binaries and UI
rsi_h2="$scratch/rsi-h2"
mkdir -p "$rsi_h2/bin" "$rsi_h2/web"
for bin_name in spawn spawn-node-gateway spawn-hc; do
  printf '#!/usr/bin/env bash\necho "legacy2-%s"\n' "$bin_name" >"$rsi_h2/bin/$bin_name"
  chmod 755 "$rsi_h2/bin/$bin_name"
done
printf '<html>LEGACY2_UI</html>\n' >"$rsi_h2/web/index.html"
make_release "$rsi_h2" "v2" "control-plane" "dir"
export MOCK_RSI_DIR="$rsi_h2"
rm -f "$MOCK_SYSCTL_STATE"/*
rc=0
SPAWN_UPGRADE_NOW_EPOCH=2100 \
  bash "$upgrade_sh" --rsi-dir "$rsi_h2" --role control-plane --version v2 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/h2a.out" 2>&1 || rc=$?
check "(h2) legacy host healthy upgrade v2 exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(h2) previous points to pre-upgrade-* snapshot" \
  bash -c '[[ "$(basename "$(readlink "$1/previous")")" == pre-upgrade-* ]]' _ "$rsi_h2"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_h2" --role control-plane --rollback \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/h2b.out" 2>&1 || rc=$?
check "(h2) manual --rollback to legacy snapshot exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(h2) manual --rollback restored legacy2 spawn-hc and web UI" \
  bash -c '[ "$("$1/bin/spawn-hc")" = "legacy2-spawn-hc" ] && grep -q "LEGACY2_UI" "$1/web/index.html"' _ "$rsi_h2"

# -----------------------------------------------------------------------------
# Scenario (i) #1: Watchdog yields (superseded) when install_build replaces symlinks
# -----------------------------------------------------------------------------
rsi_i="$scratch/rsi-i"
seed_initial_v1 "$rsi_i" "control-plane"
make_release "$rsi_i" "v2" "control-plane" "dir"
export MOCK_RSI_DIR="$rsi_i"
rm -f "$MOCK_SYSCTL_STATE"/*
SPAWN_UPGRADE_NOW_EPOCH=3000 \
  bash "$upgrade_sh" --rsi-dir "$rsi_i" --role control-plane --version v2 \
  --watch-window-secs 600 --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null

# Simulate deploy.sh install_build replacing symlinks with regular files/dirs.
rm -f "$rsi_i/bin/spawn" "$rsi_i/web"
printf '#!/usr/bin/env bash\necho "LANDED_MAIN_BUILD"\n' >"$rsi_i/bin/spawn"
chmod 755 "$rsi_i/bin/spawn"
mkdir -p "$rsi_i/web"
printf '<html>LANDED_MAIN_UI</html>\n' >"$rsi_i/web/index.html"
echo "503" >"$MOCK_SYSCTL_STATE/serve_code"
: >"$MOCK_EVENTS_LOG"

rc=0
SPAWN_UPGRADE_NOW_EPOCH=3030 \
  bash "$watchdog_sh" --rsi-dir "$rsi_i" --failure-threshold 1 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/i1.out" 2>&1 || rc=$?
check "(i) superseded watchdog exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(i) state transitioned to status=superseded" jq_ok '.status == "superseded"' "$rsi_i/upgrade-state.json"
check "(i) audit logged superseded event" grep -q '"event":"superseded"' "$rsi_i/upgrade-audit.jsonl"
check "(i) landed regular bin/spawn and web/ preserved untouched" \
  bash -c '[ ! -L "$1/bin/spawn" ] && [ "$("$1/bin/spawn")" = "LANDED_MAIN_BUILD" ] && [ ! -L "$1/web" ] && grep -q "LANDED_MAIN_UI" "$1/web/index.html"' _ "$rsi_i"
check "(i) zero systemctl restarts triggered on superseded" bash -c '! grep -q "^systemctl:restart:" "$1"' _ "$MOCK_EVENTS_LOG"

# -----------------------------------------------------------------------------
# Scenario (j) #2: Worker crash-loop caught inside --worker-settle-secs
# -----------------------------------------------------------------------------
rsi_j="$scratch/rsi-j"
seed_initial_v1 "$rsi_j" "worker-node"
make_release "$rsi_j" "v2" "worker-node" "none"
make_release "$rsi_j" "v3-crashloop" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_j"
rm -f "$MOCK_SYSCTL_STATE"/*
bash "$upgrade_sh" --rsi-dir "$rsi_j" --role worker-node --version v2 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null

# Initial poll passes (poll #1 active/running), poll #2 (during settle) simulates crash loop.
echo "v3-crashloop" >"$MOCK_SYSCTL_STATE/crash_after_polls_on.spawn-loop.service"
echo "2" >"$MOCK_SYSCTL_STATE/crash_after_polls_limit.spawn-loop.service"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_j" --role worker-node --version v3-crashloop \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 2 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/j1.out" 2>&1 || rc=$?
check "(j) crash-looping worker caught during settle window exit 3 (got $rc)" [ "$rc" -eq 3 ]
check "(j) current rolled back to releases/v2" [ "$(readlink "$rsi_j/current")" = "releases/v2" ]
check "(j) crashloop release NEVER recorded active / verified healthy" \
  bash -c '! grep -q "\"to_version\":\"v3-crashloop\".*\"verified healthy\"" "$1/upgrade-audit.jsonl"' _ "$rsi_j"

# -----------------------------------------------------------------------------
# Scenario (k) #3 & #6: Stopped units respected + 0 active units fail closed
# -----------------------------------------------------------------------------
rsi_k="$scratch/rsi-k"
seed_initial_v1 "$rsi_k" "worker-node"
make_release "$rsi_k" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_k"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
: >"$MOCK_EVENTS_LOG"

rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_k" --role worker-node --version v2 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/k1.out" 2>&1 || rc=$?
check "(k1) partial active worker upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(k1) stopped spawn-integrate/spawn-node were NEVER restarted" \
  bash -c '! grep -qE "^systemctl:restart:(spawn-integrate|spawn-node)\.service$" "$1" && grep -qx "systemctl:restart:spawn-loop.service" "$1"' _ "$MOCK_EVENTS_LOG"
check "(k1) stopped units stayed inactive" \
  bash -c '[ "$(cat "$1/active.spawn-integrate.service")" = "inactive" ] && [ "$(cat "$1/active.spawn-node.service")" = "inactive" ]' _ "$MOCK_SYSCTL_STATE"

# 0 active units must fail closed unless --allow-no-active-units is set
rsi_k2="$scratch/rsi-k2"
seed_initial_v1 "$rsi_k2" "worker-node"
make_release "$rsi_k2" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_k2"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_k2" --role worker-node --version v2 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/k2a.out" 2>&1 || rc=$?
check "(k2) 0 active units fails closed exit 1 (got $rc)" [ "$rc" -eq 1 ]
check "(k2) current stayed releases/v1 and state file absent" \
  bash -c '[ "$(readlink "$1/current")" = "releases/v1" ] && [ ! -e "$1/upgrade-state.json" ]' _ "$rsi_k2"

rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_k2" --role worker-node --version v2 --allow-no-active-units \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/k2b.out" 2>&1 || rc=$?
check "(k2) --allow-no-active-units permits 0-unit upgrade exit 0 (got $rc)" [ "$rc" -eq 0 ]
check "(k2) --allow-no-active-units does NOT falsely claim 'verified healthy'" \
  bash -c '! grep -q "verified healthy" "$1/upgrade-audit.jsonl" "$1/upgrade-state.json" "$2"' _ "$rsi_k2" "$scratch/k2b.out"
check "(k2) --allow-no-active-units records honest staged 0-unit status in state and audit" \
  bash -c 'jq -e ".status == \"active\" and (.reason | contains(\"staged (0 active units\"))" "$1/upgrade-state.json" >/dev/null && grep -q "staged (0 active units" "$1/upgrade-audit.jsonl"' _ "$rsi_k2"

# -----------------------------------------------------------------------------
# Scenario (l) #4: Full secret redaction across state, audit, stdout, and stderr
# -----------------------------------------------------------------------------
rsi_l="$scratch/rsi-l"
seed_initial_v1 "$rsi_l" "control-plane"
make_release "$rsi_l" "v2" "control-plane" "dir"
export MOCK_RSI_DIR="$rsi_l"
rm -f "$MOCK_SYSCTL_STATE"/*
SPAWN_UPGRADE_NOW_EPOCH=4000 \
  bash "$upgrade_sh" --rsi-dir "$rsi_l" --role control-plane --version v2 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null 2>&1

# Watchdog failure tick with credentialed serve-url must redact both state/audit and stderr.
echo "503" >"$MOCK_SYSCTL_STATE/serve_code"
SPAWN_UPGRADE_NOW_EPOCH=4010 \
  bash "$watchdog_sh" --rsi-dir "$rsi_l" --failure-threshold 3 \
  --serve-url "https://wdadmin:CANARY_WD_SECRET@127.0.0.1:8787/" \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/lwd.stdout" 2>"$scratch/lwd.stderr"

# Run explicit --rollback with multiple secret token forms + credentialed probe URL failing stderr.
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_l" --role control-plane --rollback \
  --serve-url "https://admin:CANARY_URL_SECRET@127.0.0.1:8787/" \
  --reason 'Bearer CANARY_BEARER; Basic CANARY_BASIC; password=CANARY_PASS token="CANARY_TOK" secret:CANARY_SEC api_key=CANARY_KEY Authorization: CANARY_AUTH {"password":"CANARY_JSON_PW"} --password CANARY_FLAG_PW passphrase=CANARY_PASSPHRASE Cookie: session=CANARY_COOKIE key=CANARY_RAW_KEY sk-CANARY_SK_TOKEN_999 keep_task-1234 disk-check' \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/l.stdout" 2>"$scratch/l.stderr" || rc=$?
check "(l) secret canary rollback failed health as simulated (rc=$rc)" [ "$rc" -eq 4 ]
check "(l) zero canary secret leaks across state, audit, stdout, and stderr" \
  bash -c '! grep -qE "CANARY_WD_SECRET|CANARY_URL_SECRET|CANARY_BEARER|CANARY_BASIC|CANARY_PASS|CANARY_TOK|CANARY_SEC|CANARY_KEY|CANARY_AUTH|CANARY_JSON_PW|CANARY_FLAG_PW|CANARY_PASSPHRASE|CANARY_COOKIE|CANARY_RAW_KEY|CANARY_SK_TOKEN_999" "$1/upgrade-state.json" "$1/upgrade-audit.jsonl" "$2" "$3" "$4" "$5"' \
  _ "$rsi_l" "$scratch/l.stdout" "$scratch/l.stderr" "$scratch/lwd.stdout" "$scratch/lwd.stderr"
check "(l) benign task-1234 and disk-check preserved unmangled in state" \
  bash -c 'grep -q "keep_task-1234" "$1/upgrade-state.json" && grep -q "disk-check" "$1/upgrade-state.json"' _ "$rsi_l"
check "(l) redacted markers written to state and both stderr logs" \
  bash -c 'grep -q "<redacted>" "$1/upgrade-state.json" && grep -q "<url>" "$2" && grep -q "<url>" "$3"' _ "$rsi_l" "$scratch/l.stderr" "$scratch/lwd.stderr"

# Failing pre-backup hook & failing init-db stderr must be redacted before reaching stderr.
rsi_l2="$scratch/rsi-l2"
seed_initial_v1 "$rsi_l2" "control-plane"
make_release "$rsi_l2" "v2" "control-plane" "dir"
export MOCK_RSI_DIR="$rsi_l2"
rm -f "$MOCK_SYSCTL_STATE"/*
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_l2" --role control-plane --version v2 \
  --pre-backup-cmd 'echo "hookout https://bk:CANARY_HOOK_URL@127.0.0.1/db sk-CANARY_HOOK_SK_1234"; echo "hookerr postgres://db:CANARY_HOOK_ERR_PW@127.0.0.1:5432/spawn Cookie: session=CANARY_HOOK_COOKIE" >&2; exit 1' \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/lh.stdout" 2>"$scratch/lh.stderr" || rc=$?
check "(l2) failing pre-backup hook exits 1 (got $rc)" [ "$rc" -eq 1 ]
check "(l2) zero hook secret leaks in stdout or stderr" \
  bash -c '! grep -qE "CANARY_HOOK_URL|CANARY_HOOK_SK_1234|CANARY_HOOK_ERR_PW|CANARY_HOOK_COOKIE" "$1" "$2" && grep -q "<url>" "$2" && grep -q "<redacted>" "$2"' _ "$scratch/lh.stdout" "$scratch/lh.stderr"

cat >"$rsi_l2/releases/v2/spawn" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [ "${1-}" = "init-db" ]; then
  echo 'initdb failed: postgres://m:CANARY_INITDB_PW@127.0.0.1/spawn {"password":"CANARY_INITDB_JSON"} --password CANARY_INITDB_FLAG key=CANARY_INITDB_KEY sk-CANARY_INITDB_SK_1234' >&2
  exit 1
fi
exit 0
EOF
chmod 755 "$rsi_l2/releases/v2/spawn"
rehash_release "$rsi_l2/releases/v2"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_l2" --role control-plane --version v2 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/li.stdout" 2>"$scratch/li.stderr" || rc=$?
check "(l3) failing init-db triggers auto-rollback exit 3 (got $rc)" [ "$rc" -eq 3 ]
check "(l3) zero init-db secret leaks across stdout, stderr, state, and audit" \
  bash -c '! grep -qE "CANARY_INITDB_PW|CANARY_INITDB_JSON|CANARY_INITDB_FLAG|CANARY_INITDB_KEY|CANARY_INITDB_SK_1234" "$1" "$2" "$3/upgrade-state.json" "$3/upgrade-audit.jsonl" && grep -q "<url>" "$2" && grep -q "<redacted>" "$2"' _ "$scratch/li.stdout" "$scratch/li.stderr" "$rsi_l2"

# -----------------------------------------------------------------------------
# Scenario (m) #5: Hook closes flock FD so background child never holds lock
# -----------------------------------------------------------------------------
rsi_m="$scratch/rsi-m"
seed_initial_v1 "$rsi_m" "control-plane"
make_release "$rsi_m" "v2" "control-plane" "dir"
make_release "$rsi_m" "v3" "control-plane" "dir"
export MOCK_RSI_DIR="$rsi_m"
rm -f "$MOCK_SYSCTL_STATE"/*

rc=0
SPAWN_UPGRADE_NOW_EPOCH=5000 \
  bash "$upgrade_sh" --rsi-dir "$rsi_m" --role control-plane --version v2 \
  --pre-backup-cmd "sleep 20 </dev/null >/dev/null 2>&1 & echo \$! >'$scratch/bg_hook.pid'" \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/m1.out" 2>&1 || rc=$?
bg_hook_pid=$(cat "$scratch/bg_hook.pid")
check "(m) hook spawned background child $bg_hook_pid while upgrade exited 0 (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && kill -0 "$2"' _ "$rc" "$bg_hook_pid"

rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_m" --role control-plane --version v3 --dry-run \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/m2.out" 2>&1 || rc=$?
check "(m) subsequent self-upgrade --dry-run acquired lock immediately (got $rc)" [ "$rc" -eq 0 ]

rc=0
SPAWN_UPGRADE_NOW_EPOCH=5010 \
  bash "$watchdog_sh" --rsi-dir "$rsi_m" --failure-threshold 3 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/m3.out" 2>&1 || rc=$?
check "(m) subsequent watchdog tick acquired lock cleanly without 'lock held' (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && ! grep -q "lock held" "$2"' _ "$rc" "$scratch/m3.out"
kill "$bg_hook_pid" 2>/dev/null || true
wait "$bg_hook_pid" 2>/dev/null || true
bg_hook_pid=""

# -----------------------------------------------------------------------------
# Scenario (n) R4: Owner clean-stop vs crash distinction (watchdog & --rollback)
# -----------------------------------------------------------------------------
# (n0) Mock Wants=self-check: bare `systemctl restart spawn-integrate.service` (without --job-mode=ignore-requirements) pulls up inactive spawn-loop.service.
rsi_n0="$scratch/rsi-n0"
seed_initial_v1 "$rsi_n0" "worker-node"
export MOCK_RSI_DIR="$rsi_n0"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
"$mock_bin/systemctl" --user stop spawn-loop.service
echo "$rsi_n0/bin/spawn init-db" >"$MOCK_SYSCTL_STATE/execstartpre.spawn-loop.service"
: >"$MOCK_EVENTS_LOG"
"$mock_bin/systemctl" --user restart spawn-integrate.service
check "(n0) mock Wants= pulls up stopped spawn-loop when --job-mode=ignore-requirements is omitted" \
  bash -c '[ "$(cat "$1/activestate.spawn-loop.service")" = "active" ] && grep -qx "systemctl:wants-start:spawn-loop.service" "$2" && grep -qx "spawn:v1:init-db" "$2"' \
  _ "$MOCK_SYSCTL_STATE" "$MOCK_EVENTS_LOG"

# (n1) Both spawn-loop and spawn-integrate active -> owner stops spawn-loop -> 4 watchdog ticks exit 0, no rollback, loop stays inactive.
rsi_n1="$scratch/rsi-n1"
seed_initial_v1 "$rsi_n1" "worker-node"
make_release "$rsi_n1" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_n1"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
SPAWN_UPGRADE_NOW_EPOCH=6000 \
  bash "$upgrade_sh" --rsi-dir "$rsi_n1" --role worker-node --version v2 \
  --watch-window-secs 600 --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null
"$mock_bin/systemctl" --user stop spawn-loop.service
: >"$MOCK_EVENTS_LOG"
n1_ok=1
for tick in 1 2 3 4; do
  rc=0
  SPAWN_UPGRADE_NOW_EPOCH=$((6000 + tick * 30)) \
    bash "$watchdog_sh" --rsi-dir "$rsi_n1" --failure-threshold 3 \
    --probe-retries 1 --probe-interval 0 \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/n1-$tick.out" 2>&1 || rc=$?
  [ "$rc" -eq 0 ] || n1_ok=0
done
check "(n1) owner stops spawn-loop: 4 watchdog ticks exit 0 without rollback" \
  bash -c '[ "$1" -eq 1 ] && jq -e ".status == \"active\" and .consecutive_failures == 0 and .current_version == \"v2\"" "$2/upgrade-state.json" >/dev/null && [ "$(readlink "$2/current")" = "releases/v2" ] && ! grep -q "^systemctl:restart:" "$3" && [ "$(cat "$4/activestate.spawn-loop.service")" = "inactive" ]' \
  _ "$n1_ok" "$rsi_n1" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"

# (n2) Both spawn-loop and spawn-integrate active -> owner stops spawn-integrate only -> 4 watchdog ticks exit 0, no rollback, integrate stays inactive.
rsi_n2="$scratch/rsi-n2"
seed_initial_v1 "$rsi_n2" "worker-node"
make_release "$rsi_n2" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_n2"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
SPAWN_UPGRADE_NOW_EPOCH=6200 \
  bash "$upgrade_sh" --rsi-dir "$rsi_n2" --role worker-node --version v2 \
  --watch-window-secs 600 --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null
"$mock_bin/systemctl" --user stop spawn-integrate.service
: >"$MOCK_EVENTS_LOG"
n2_ok=1
for tick in 1 2 3 4; do
  rc=0
  SPAWN_UPGRADE_NOW_EPOCH=$((6200 + tick * 30)) \
    bash "$watchdog_sh" --rsi-dir "$rsi_n2" --failure-threshold 3 \
    --probe-retries 1 --probe-interval 0 \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/n2-$tick.out" 2>&1 || rc=$?
  [ "$rc" -eq 0 ] || n2_ok=0
done
check "(n2) owner stops spawn-integrate only: 4 watchdog ticks exit 0 without rollback" \
  bash -c '[ "$1" -eq 1 ] && jq -e ".status == \"active\" and .consecutive_failures == 0 and .current_version == \"v2\"" "$2/upgrade-state.json" >/dev/null && [ "$(readlink "$2/current")" = "releases/v2" ] && ! grep -q "^systemctl:restart:" "$3" && [ "$(cat "$4/activestate.spawn-integrate.service")" = "inactive" ]' \
  _ "$n2_ok" "$rsi_n2" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"

# (n3) Only spawn-loop active -> owner stops spawn-loop (0 remaining units) -> 4 watchdog ticks exit 0, no rollback.
rsi_n3="$scratch/rsi-n3"
seed_initial_v1 "$rsi_n3" "worker-node"
make_release "$rsi_n3" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_n3"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
SPAWN_UPGRADE_NOW_EPOCH=6400 \
  bash "$upgrade_sh" --rsi-dir "$rsi_n3" --role worker-node --version v2 \
  --watch-window-secs 600 --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null
"$mock_bin/systemctl" --user stop spawn-loop.service
: >"$MOCK_EVENTS_LOG"
n3_ok=1
for tick in 1 2 3 4; do
  rc=0
  SPAWN_UPGRADE_NOW_EPOCH=$((6400 + tick * 30)) \
    bash "$watchdog_sh" --rsi-dir "$rsi_n3" --failure-threshold 3 \
    --probe-retries 1 --probe-interval 0 \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/n3-$tick.out" 2>&1 || rc=$?
  [ "$rc" -eq 0 ] || n3_ok=0
done
check "(n3) only unit cleanly stopped: 4 watchdog ticks exit 0 without rollback" \
  bash -c '[ "$1" -eq 1 ] && jq -e ".status == \"active\" and .consecutive_failures == 0 and .current_version == \"v2\"" "$2/upgrade-state.json" >/dev/null && [ "$(readlink "$2/current")" = "releases/v2" ] && ! grep -q "^systemctl:restart:" "$3" && [ "$(cat "$4/activestate.spawn-loop.service")" = "inactive" ]' \
  _ "$n3_ok" "$rsi_n3" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"

# (n4) Crash vs clean stop: spawn-integrate cleanly stopped (Result=success), spawn-loop crashed (Result=exit-code) -> watchdog rolls back & restarts ONLY spawn-loop.
"$mock_bin/systemctl" --user stop spawn-integrate.service >/dev/null 2>&1 || true
rsi_n4="$scratch/rsi-n4"
seed_initial_v1 "$rsi_n4" "worker-node"
make_release "$rsi_n4" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_n4"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
SPAWN_UPGRADE_NOW_EPOCH=6600 \
  bash "$upgrade_sh" --rsi-dir "$rsi_n4" --role worker-node --version v2 \
  --watch-window-secs 600 --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null
"$mock_bin/systemctl" --user stop spawn-integrate.service
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/activestate.spawn-loop.service"
echo "dead" >"$MOCK_SYSCTL_STATE/substate.spawn-loop.service"
echo "exit-code" >"$MOCK_SYSCTL_STATE/result.spawn-loop.service"
: >"$MOCK_EVENTS_LOG"
for tick in 1 2 3; do
  SPAWN_UPGRADE_NOW_EPOCH=$((6600 + tick * 30)) \
    bash "$watchdog_sh" --rsi-dir "$rsi_n4" --failure-threshold 3 \
    --probe-retries 1 --probe-interval 0 \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/n4-$tick.out" 2>&1
done
check "(n4) Result=exit-code crash STILL triggers watchdog rollback while cleanly stopped unit stays inactive" \
  bash -c 'jq -e ".status == \"rolled_back\" and .current_version == \"v1\"" "$1/upgrade-state.json" >/dev/null && [ "$(readlink "$1/current")" = "releases/v1" ] && grep -qx "systemctl:restart:spawn-loop.service" "$2" && ! grep -q "^systemctl:restart:spawn-integrate\.service$" "$2" && [ "$(cat "$3/activestate.spawn-integrate.service")" = "inactive" ] && [ "$(cat "$3/activestate.spawn-loop.service")" = "active" ]' \
  _ "$rsi_n4" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"

# (n5a) Scenario D: Owner stops spawn-loop (while spawn-integrate remains active) -> manual --rollback exits 0, restarts integrate with --job-mode=ignore-requirements, keeps loop inactive (no Wants= start or init-db).
rsi_n5a="$scratch/rsi-n5a"
seed_initial_v1 "$rsi_n5a" "worker-node"
make_release "$rsi_n5a" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_n5a"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
echo "$rsi_n5a/bin/spawn init-db" >"$MOCK_SYSCTL_STATE/execstartpre.spawn-loop.service"
bash "$upgrade_sh" --rsi-dir "$rsi_n5a" --role worker-node --version v2 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null
"$mock_bin/systemctl" --user stop spawn-loop.service
: >"$MOCK_EVENTS_LOG"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_n5a" --role worker-node --rollback \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/n5a.out" 2>&1 || rc=$?
check "(n5a) Scenario D: manual --rollback with stopped spawn-loop exits 0, restarts integrate without Wants= starting loop (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\" and .current_version == \"v1\"" "$2/upgrade-state.json" >/dev/null && [ "$(readlink "$2/current")" = "releases/v1" ] && ! grep -q "^systemctl:restart:spawn-loop\.service$" "$3" && ! grep -q "^systemctl:wants-start:spawn-loop\.service$" "$3" && ! grep -q "^spawn:v1:init-db$" "$3" && grep -qx "systemctl:restart:spawn-integrate.service" "$3" && [ "$(cat "$4/activestate.spawn-loop.service")" = "inactive" ] && [ "$(cat "$4/substate.spawn-loop.service")" = "dead" ] && [ "$(cat "$4/activestate.spawn-integrate.service")" = "active" ]' \
  _ "$rc" "$rsi_n5a" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"

# (n5b) Owner stops sole unit spawn-loop -> manual --rollback exits 0, restores symlinks, 0 restarts, loop stays inactive.
rsi_n5b="$scratch/rsi-n5b"
seed_initial_v1 "$rsi_n5b" "worker-node"
make_release "$rsi_n5b" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_n5b"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
bash "$upgrade_sh" --rsi-dir "$rsi_n5b" --role worker-node --version v2 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null
"$mock_bin/systemctl" --user stop spawn-loop.service
: >"$MOCK_EVENTS_LOG"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_n5b" --role worker-node --rollback \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/n5b.out" 2>&1 || rc=$?
check "(n5b) manual --rollback when sole unit is cleanly stopped exits 0 with 0 restarts (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\" and .current_version == \"v1\"" "$2/upgrade-state.json" >/dev/null && [ "$(readlink "$2/current")" = "releases/v1" ] && ! grep -q "^systemctl:restart:" "$3" && [ "$(cat "$4/activestate.spawn-loop.service")" = "inactive" ]' \
  _ "$rc" "$rsi_n5b" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"

# (n6) Scenario G: Owner stops spawn-loop BEFORE upgrade while spawn-integrate is active -> upgrade v1->v2 restarts integrate without Wants= starting loop or running v2 init-db.
rsi_n6="$scratch/rsi-n6"
seed_initial_v1 "$rsi_n6" "worker-node"
make_release "$rsi_n6" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_n6"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
echo "$rsi_n6/bin/spawn init-db" >"$MOCK_SYSCTL_STATE/execstartpre.spawn-loop.service"
"$mock_bin/systemctl" --user stop spawn-loop.service
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=6800 \
  bash "$upgrade_sh" --rsi-dir "$rsi_n6" --role worker-node --version v2 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/n6.out" 2>&1 || rc=$?
check "(n6) Scenario G: upgrade with pre-stopped spawn-loop restarts integrate without Wants= starting loop or running init-db (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && [ "$(readlink "$2/current")" = "releases/v2" ] && grep -qx "systemctl:restart:spawn-integrate.service" "$3" && ! grep -q "^systemctl:restart:spawn-loop\.service$" "$3" && ! grep -q "^systemctl:wants-start:spawn-loop\.service$" "$3" && ! grep -q "^spawn:v2:init-db$" "$3" && [ "$(cat "$4/activestate.spawn-loop.service")" = "inactive" ] && [ "$(cat "$4/substate.spawn-loop.service")" = "dead" ] && [ "$(cat "$4/activestate.spawn-integrate.service")" = "active" ]' \
  _ "$rc" "$rsi_n6" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"

# (n7) Scenario C: Owner stops spawn-loop cleanly, spawn-integrate crashes -> 3 watchdog ticks roll back and restart integrate without Wants= starting loop.
rsi_n7="$scratch/rsi-n7"
seed_initial_v1 "$rsi_n7" "worker-node"
make_release "$rsi_n7" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_n7"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
echo "$rsi_n7/bin/spawn init-db" >"$MOCK_SYSCTL_STATE/execstartpre.spawn-loop.service"
SPAWN_UPGRADE_NOW_EPOCH=7000 \
  bash "$upgrade_sh" --rsi-dir "$rsi_n7" --role worker-node --version v2 \
  --watch-window-secs 600 --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null
"$mock_bin/systemctl" --user stop spawn-loop.service
echo "activating" >"$MOCK_SYSCTL_STATE/activestate.spawn-integrate.service"
echo "auto-restart" >"$MOCK_SYSCTL_STATE/substate.spawn-integrate.service"
echo "exit-code" >"$MOCK_SYSCTL_STATE/result.spawn-integrate.service"
echo "1" >"$MOCK_SYSCTL_STATE/nrestarts.spawn-integrate.service"
: >"$MOCK_EVENTS_LOG"
n7_ok=1
for tick in 1 2 3; do
  rc=0
  SPAWN_UPGRADE_NOW_EPOCH=$((7000 + tick * 30)) \
    bash "$watchdog_sh" --rsi-dir "$rsi_n7" --failure-threshold 3 \
    --probe-retries 1 --probe-interval 0 \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/n7-$tick.out" 2>&1 || rc=$?
  [ "$rc" -eq 0 ] || n7_ok=0
done
check "(n7) Scenario C: stopped spawn-loop + crashing spawn-integrate -> watchdog rollback restarts integrate without Wants= starting loop" \
  bash -c '[ "$1" -eq 1 ] && jq -e ".status == \"rolled_back\" and .current_version == \"v1\"" "$2/upgrade-state.json" >/dev/null && [ "$(readlink "$2/current")" = "releases/v1" ] && grep -qx "systemctl:restart:spawn-integrate.service" "$3" && ! grep -q "^systemctl:restart:spawn-loop\.service$" "$3" && ! grep -q "^systemctl:wants-start:spawn-loop\.service$" "$3" && ! grep -q "^spawn:v1:init-db$" "$3" && [ "$(cat "$4/activestate.spawn-loop.service")" = "inactive" ] && [ "$(cat "$4/substate.spawn-loop.service")" = "dead" ] && [ "$(cat "$4/activestate.spawn-integrate.service")" = "active" ]' \
  _ "$n7_ok" "$rsi_n7" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"

# Unit sanity checks matching systemd/test-sync-units invariants
check "(units) spawn-upgrade-watchdog.service is regular file without spawn.env/DATABASE_URL" \
  bash -c '[ -f "$1" ] && [ ! -L "$1" ] && ! grep -qiE "spawn\.env|DATABASE_URL" "$1"' _ "$unit_service"
check "(units) spawn-upgrade-watchdog.timer is regular file under timers.target" \
  bash -c '[ -f "$1" ] && [ ! -L "$1" ] && grep -q "WantedBy=timers.target" "$1"' _ "$unit_timer"

# -----------------------------------------------------------------------------
# Scenario (o) PR #281 Blocker 1: control-plane snapshot drop-ins (legacy + Go/UDS)
# -----------------------------------------------------------------------------
add_snapshot_artifacts() {
  local rdir=$1 cov=${2:-1} reg=${3:-1}
  if [ "$cov" -eq 1 ]; then
    printf '{"root":".","registry_path":"docs/feature-map/registry.json","registry_writable":false,"read_only_reason":"precomputed","report":{"schema_version":1},"features":[]}\n' >"$rdir/feature-coverage.json"
    chmod 0644 "$rdir/feature-coverage.json"
  fi
  if [ "$reg" -eq 1 ]; then
    printf '{"schema_version":1,"initiative_id":"spawn","boundary":{"project_name":"Spawn","description":"d","included_categories":[],"exclusions":[]},"features":[]}\n' >"$rdir/registry.json"
    chmod 0644 "$rdir/registry.json"
  fi
  rehash_release "$rdir"
}

cp_units_o="$scratch/units-o"
mkdir -p "$cp_units_o"

# (o1) Release without snapshot artifacts -> no drop-ins, no daemon-reload
rsi_o1="$scratch/rsi-o1"
seed_initial_v1 "$rsi_o1" "control-plane"
make_release "$rsi_o1" "v2-live" "control-plane" "dir"
export MOCK_RSI_DIR="$rsi_o1"
rm -rf "$cp_units_o"/* "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-serve.service"
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-node-gateway.service"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UNIT_DIR="$cp_units_o" SPAWN_UPGRADE_NOW_EPOCH=7100 \
  bash "$upgrade_sh" --rsi-dir "$rsi_o1" --role control-plane --version v2-live \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/o1.out" 2>&1 || rc=$?
check "(o1) control-plane without snapshot artifacts exits 0, no drop-in, no daemon-reload (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && [ ! -e "$2/spawn-serve.service.d/50-feature-coverage-snapshot.conf" ] && [ ! -e "$2/spawn-core.service.d/50-feature-coverage-snapshot.conf" ] && ! grep -q "daemon-reload" "$3"' \
  _ "$rc" "$cp_units_o" "$MOCK_EVENTS_LOG"

# (o2) Missing one of the two snapshot artifacts -> no drop-ins
for partial_mode in "cov-only" "reg-only"; do
  rsi_op="$scratch/rsi-o2-$partial_mode"
  seed_initial_v1 "$rsi_op" "control-plane"
  make_release "$rsi_op" "v2-partial" "control-plane" "dir"
  if [ "$partial_mode" = "cov-only" ]; then
    add_snapshot_artifacts "$rsi_op/releases/v2-partial" 1 0
  else
    add_snapshot_artifacts "$rsi_op/releases/v2-partial" 0 1
  fi
  export MOCK_RSI_DIR="$rsi_op"
  rm -rf "$cp_units_o"/* "$MOCK_SYSCTL_STATE"/*
  echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-serve.service"
  echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-node-gateway.service"
  : >"$MOCK_EVENTS_LOG"
  rc=0
  SPAWN_UNIT_DIR="$cp_units_o" SPAWN_UPGRADE_NOW_EPOCH=7150 \
    bash "$upgrade_sh" --rsi-dir "$rsi_op" --role control-plane --version v2-partial \
    --probe-retries 1 --probe-interval 0 \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/o2-$partial_mode.out" 2>&1 || rc=$?
  check "(o2:$partial_mode) partial snapshot artifacts leave drop-ins absent (got $rc)" \
    bash -c '[ "$1" -eq 0 ] && [ ! -e "$2/spawn-serve.service.d/50-feature-coverage-snapshot.conf" ] && [ ! -e "$2/spawn-core.service.d/50-feature-coverage-snapshot.conf" ] && ! grep -q "daemon-reload" "$3"' \
    _ "$rc" "$cp_units_o" "$MOCK_EVENTS_LOG"
done

# (o3) Release with both verified snapshot artifacts -> creates 0644 drop-ins for serve+core and daemon-reloads before restart
rsi_o3="$scratch/rsi-o3"
seed_initial_v1 "$rsi_o3" "control-plane"
make_release "$rsi_o3" "v2-snap" "control-plane" "dir"
add_snapshot_artifacts "$rsi_o3/releases/v2-snap" 1 1
export MOCK_RSI_DIR="$rsi_o3"
rm -rf "$cp_units_o"/* "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-serve.service"
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-node-gateway.service"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UNIT_DIR="$cp_units_o" SPAWN_UPGRADE_NOW_EPOCH=7200 \
  bash "$upgrade_sh" --rsi-dir "$rsi_o3" --role control-plane --version v2-snap \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/o3.out" 2>&1 || rc=$?
serve_dropin="$cp_units_o/spawn-serve.service.d/50-feature-coverage-snapshot.conf"
core_dropin="$cp_units_o/spawn-core.service.d/50-feature-coverage-snapshot.conf"
check "(o3) verified snapshot release installs 0644 drop-ins and daemon-reloads before restarting serve (got $rc)" \
  bash -c '
    [ "$1" -eq 0 ] &&
    [ -f "$2" ] && [ "$(stat -c %a "$2")" = 644 ] &&
    [ -f "$3" ] && [ "$(stat -c %a "$3")" = 644 ] &&
    grep -qxF "Environment=SPAWN_FEATURE_COVERAGE_SNAPSHOT=$4/current/feature-coverage.json" "$2" &&
    grep -qxF "Environment=SPAWN_FEATURE_REGISTRY=$4/current/registry.json" "$2" &&
    grep -qxF "Environment=SPAWN_FEATURE_COVERAGE_SNAPSHOT=$4/current/feature-coverage.json" "$3" &&
    grep -qxF "Environment=SPAWN_FEATURE_REGISTRY=$4/current/registry.json" "$3" &&
    awk "/^systemctl:daemon-reload:/{d=NR} /^systemctl:restart:spawn-serve\\.service$/{r=NR} END{exit !(d && r && d < r)}" "$5"
  ' _ "$rc" "$serve_dropin" "$core_dropin" "$rsi_o3" "$MOCK_EVENTS_LOG"

# (o4) Go/UDS control-plane (--units spawn-core.service) with verified snapshots enables spawn-core drop-in before restart
cp_units_go="$scratch/units-o-go"
mkdir -p "$cp_units_go"
rm -rf "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-core.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-serve.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node-gateway.service"
make_release "$rsi_o3" "v3-snap-go" "control-plane" "dir"
add_snapshot_artifacts "$rsi_o3/releases/v3-snap-go" 1 1
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=7250 \
  bash "$upgrade_sh" --rsi-dir "$rsi_o3" --unit-dir "$cp_units_go" --role control-plane --units spawn-core.service --version v3-snap-go \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/o4.out" 2>&1 || rc=$?
check "(o4) Go/UDS control-plane enables spawn-core drop-in and daemon-reloads before restarting spawn-core (got $rc)" \
  bash -c '
    [ "$1" -eq 0 ] &&
    [ -f "$2/spawn-core.service.d/50-feature-coverage-snapshot.conf" ] &&
    grep -qxF "Environment=SPAWN_FEATURE_COVERAGE_SNAPSHOT=$3/current/feature-coverage.json" "$2/spawn-core.service.d/50-feature-coverage-snapshot.conf" &&
    awk "/^systemctl:daemon-reload:/{d=NR} /^systemctl:restart:spawn-core\\.service$/{r=NR} END{exit !(d && r && d < r)}" "$4"
  ' _ "$rc" "$cp_units_go" "$rsi_o3" "$MOCK_EVENTS_LOG"

# (o5a) Manual --rollback from snapshot v2-snap back to live v1 removes drop-ins and daemon-reloads before restart
rm -rf "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-serve.service"
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-node-gateway.service"
# Re-upgrade rsi_o3 to v2-snap cleanly so current=v2-snap, previous=v1, drop-ins active in $cp_units_o
rsi_o5="$scratch/rsi-o5"
cp_units_o5="$scratch/units-o5"
mkdir -p "$cp_units_o5"
seed_initial_v1 "$rsi_o5" "control-plane"
make_release "$rsi_o5" "v2-snap" "control-plane" "dir"
add_snapshot_artifacts "$rsi_o5/releases/v2-snap" 1 1
export MOCK_RSI_DIR="$rsi_o5"
SPAWN_UNIT_DIR="$cp_units_o5" SPAWN_UPGRADE_NOW_EPOCH=7300 \
  bash "$upgrade_sh" --rsi-dir "$rsi_o5" --role control-plane --version v2-snap \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UNIT_DIR="$cp_units_o5" SPAWN_UPGRADE_NOW_EPOCH=7320 \
  bash "$upgrade_sh" --rsi-dir "$rsi_o5" --role control-plane --rollback \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/o5a.out" 2>&1 || rc=$?
check "(o5a) manual --rollback to live v1 removes snapshot drop-ins and daemon-reloads before restart (got $rc)" \
  bash -c '
    [ "$1" -eq 0 ] &&
    [ ! -e "$2/spawn-serve.service.d/50-feature-coverage-snapshot.conf" ] &&
    [ ! -e "$2/spawn-core.service.d/50-feature-coverage-snapshot.conf" ] &&
    awk "/^systemctl:daemon-reload:/{d=NR} /^systemctl:restart:spawn-serve\\.service$/{r=NR} END{exit !(d && r && d < r)}" "$3"
  ' _ "$rc" "$cp_units_o5" "$MOCK_EVENTS_LOG"

# (o5b) Probe-failure auto-rollback from snapshot v2-snap-bad back to live v1 cleans up newly written drop-ins
rsi_o5b="$scratch/rsi-o5b"
cp_units_o5b="$scratch/units-o5b"
mkdir -p "$cp_units_o5b"
seed_initial_v1 "$rsi_o5b" "control-plane"
make_release "$rsi_o5b" "v2-snap-bad" "control-plane" "dir"
add_snapshot_artifacts "$rsi_o5b/releases/v2-snap-bad" 1 1
export MOCK_RSI_DIR="$rsi_o5b"
rm -rf "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-serve.service"
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-node-gateway.service"
echo "v2-snap-bad" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UNIT_DIR="$cp_units_o5b" SPAWN_UPGRADE_NOW_EPOCH=7350 \
  bash "$upgrade_sh" --rsi-dir "$rsi_o5b" --role control-plane --version v2-snap-bad \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/o5b.out" 2>&1 || rc=$?
check "(o5b) auto-rollback on failed snapshot release removes drop-ins cleanly (got $rc)" \
  bash -c '[ "$1" -eq 3 ] && [ "$(readlink "$2/current")" = "releases/v1" ] && [ ! -e "$3/spawn-serve.service.d/50-feature-coverage-snapshot.conf" ] && [ ! -e "$3/spawn-core.service.d/50-feature-coverage-snapshot.conf" ]' \
  _ "$rc" "$rsi_o5b" "$cp_units_o5b"

# (o6) --role worker-node NEVER creates snapshot drop-ins even if snapshot artifacts exist
rsi_o6="$scratch/rsi-o6"
cp_units_w="$scratch/units-o6-worker"
mkdir -p "$cp_units_w"
seed_initial_v1 "$rsi_o6" "worker-node"
make_release "$rsi_o6" "v2-worker" "worker-node" "none"
add_snapshot_artifacts "$rsi_o6/releases/v2-worker" 1 1
export MOCK_RSI_DIR="$rsi_o6"
rm -rf "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-integrate.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UNIT_DIR="$cp_units_w" SPAWN_UPGRADE_NOW_EPOCH=7400 \
  bash "$upgrade_sh" --rsi-dir "$rsi_o6" --role worker-node --version v2-worker \
  --worker-settle-secs 0 --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/o6.out" 2>&1 || rc=$?
check "(o6) worker-node upgrade never creates snapshot drop-ins (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && [ ! -e "$2/spawn-serve.service.d/50-feature-coverage-snapshot.conf" ] && [ ! -e "$2/spawn-core.service.d/50-feature-coverage-snapshot.conf" ] && ! grep -q "daemon-reload" "$3"' \
  _ "$rc" "$cp_units_w" "$MOCK_EVENTS_LOG"

# (o7) --dry-run on snapshot release creates no drop-ins and runs no daemon-reload
cp_units_dry="$scratch/units-o7-dry"
mkdir -p "$cp_units_dry"
export MOCK_RSI_DIR="$rsi_o3"
rm -rf "$MOCK_SYSCTL_STATE"/*
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-serve.service"
echo "active" >"$MOCK_SYSCTL_STATE/active.spawn-node-gateway.service"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UNIT_DIR="$cp_units_dry" \
  bash "$upgrade_sh" --rsi-dir "$rsi_o3" --role control-plane --version v3-snap-go --dry-run \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/o7.out" 2>&1 || rc=$?
check "(o7) --dry-run on snapshot release leaves drop-ins untouched and runs no systemctl (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && [ ! -e "$2/spawn-serve.service.d/50-feature-coverage-snapshot.conf" ] && [ ! -e "$2/spawn-core.service.d/50-feature-coverage-snapshot.conf" ] && [ ! -s "$3" ]' \
  _ "$rc" "$cp_units_dry" "$MOCK_EVENTS_LOG"

# -----------------------------------------------------------------------------
# Scenario (p): the first rollback across socket activation's units. The
# installed spawn-serve, spawn-node-gateway and spawn-core units stay
# Type=simple with NotifyAccess=main: a manual --rollback, and the
# watchdog's, to a release older than READY=1 (`no_sd_notify`) restart its
# units cleanly. The mock times out a Type=notify unit on such a release,
# which (p3) shows on the same rollback with Type=notify units installed.
# -----------------------------------------------------------------------------
for p_unit in spawn-serve spawn-node-gateway spawn-core; do
  check "(p0) $p_unit.service is Type=simple with NotifyAccess=main" \
    bash -c '! grep -q "^Type=" "$1" && grep -qx "NotifyAccess=main" "$1"' _ "$repo/deploy/systemd/$p_unit.service"
done
p_units=$scratch/units-p
p_units_notify=$scratch/units-p-notify
mkdir -p "$p_units" "$p_units_notify"
for p_unit in spawn-serve spawn-node-gateway spawn-core; do
  cp "$repo/deploy/systemd/$p_unit.service" "$p_units/"
  sed 's/^NotifyAccess=main$/Type=notify\nNotifyAccess=main/' "$repo/deploy/systemd/$p_unit.service" >"$p_units_notify/$p_unit.service"
done
check "(p0) the negative control's units say Type=notify" grep -qx "Type=notify" "$p_units_notify/spawn-serve.service"

# p_seed <rsi> <units>: v1 a release older than READY=1 and socket
# activation, v2 one with both, current v2.
p_seed() {
  local rsi=$1 rc=0
  seed_initial_v1 "$rsi" "control-plane"
  : >"$rsi/releases/v1/no_sd_notify"
  : >"$rsi/releases/v1/no_listen_fds"
  rehash_release "$rsi/releases/v1"
  make_release "$rsi" "v2" "control-plane" "dir"
  export MOCK_RSI_DIR="$rsi"
  rm -rf "${MOCK_SYSCTL_STATE:?}"/*
  SPAWN_UPGRADE_NOW_EPOCH=1000 MOCK_UNIT_DIR=$2 \
    bash "$upgrade_sh" --rsi-dir "$rsi" --role control-plane --version v2 \
    --watch-window-secs 600 --probe-retries 1 --probe-interval 0 \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$rsi.upgrade.out" 2>&1 || rc=$?
  return "$rc"
}

# p1: manual --rollback with this commit's units.
rsi_p1="$scratch/rsi-p1"
rc=0
p_seed "$rsi_p1" "$p_units" || rc=$?
check "(p1) v1 (no READY=1) -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p1" --role control-plane --rollback \
  --reason "drill across the READY=1 change" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p1.out" 2>&1 || rc=$?
check "(p1) manual --rollback to a release without READY=1 exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(p1) manual --rollback restored current -> releases/v1, status rolled_back" \
  bash -c '[ "$(readlink "$1/current")" = "releases/v1" ] && jq -e ".status == \"rolled_back\" and .current_version == \"v1\"" "$1/upgrade-state.json" >/dev/null' _ "$rsi_p1"
check "(p1) both units restarted on v1, none timed out" \
  bash -c 'grep -qx "systemctl:restart:spawn-serve.service" "$1" && grep -qx "systemctl:restart:spawn-node-gateway.service" "$1" && ! grep -q "ready-timeout" "$1"' _ "$MOCK_EVENTS_LOG"

# p2: the watchdog's rollback, with this commit's units.
rsi_p2="$scratch/rsi-p2"
rc=0
p_seed "$rsi_p2" "$p_units" || rc=$?
check "(p2) v1 (no READY=1) -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
: >"$MOCK_EVENTS_LOG"
echo "v2" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
rc=0
SPAWN_STUB_FORBID_CALL=1 SPAWN_UPGRADE_NOW_EPOCH=1080 MOCK_UNIT_DIR=$p_units \
  bash "$watchdog_sh" --rsi-dir "$rsi_p2" --failure-threshold 1 --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p2.out" 2>&1 || rc=$?
check "(p2) the watchdog rolls back to the release without READY=1 cleanly" \
  bash -c '[ "$(readlink "$1/current")" = "releases/v1" ] && jq -e ".status == \"rolled_back\" and .current_version == \"v1\"" "$1/upgrade-state.json" >/dev/null' _ "$rsi_p2"
check "(p2) the watchdog restarted both units on v1, none timed out" \
  bash -c 'grep -qx "systemctl:restart:spawn-serve.service" "$1" && grep -qx "systemctl:restart:spawn-node-gateway.service" "$1" && ! grep -q "ready-timeout" "$1"' _ "$MOCK_EVENTS_LOG"

# p3: the negative control: the same manual rollback with Type=notify units
# installed times out on the first unit and fails.
rsi_p3="$scratch/rsi-p3"
rc=0
p_seed "$rsi_p3" "$p_units_notify" || rc=$?
check "(p3) v1 -> v2 upgrade exits 0 with Type=notify units (v2 says READY=1) (got $rc)" [ "$rc" -eq 0 ]
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units_notify bash "$upgrade_sh" --rsi-dir "$rsi_p3" --role control-plane --rollback \
  --reason "drill with Type=notify units" --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p3.out" 2>&1 || rc=$?
check "(p3) with Type=notify units the same rollback fails on a READY=1 timeout (got $rc)" \
  bash -c '[ "$1" -ne 0 ] && grep -q "ready-timeout" "$2" && jq -e ".status == \"rollback_failed\"" "$3/upgrade-state.json" >/dev/null' _ "$rc" "$MOCK_EVENTS_LOG" "$rsi_p3"

# -----------------------------------------------------------------------------
# Scenario (p4)-(p7): a rollback while socket units hold the listeners. A
# release older than socket activation (`no_listen_fds`) binds its port
# itself, which the mock fails ("addr-in-use") while the unit's socket unit
# is active. The rollback stops each active socket with its unit in one
# call before restarting the unit with --job-mode=ignore-requirements (so
# Wants= does not start the socket again), and says so; a cleanly stopped
# unit's socket is left as it is; a failed stop fails the rollback.
# -----------------------------------------------------------------------------
# p_sockets <unit>...: each unit's socket unit installed and active.
p_sockets() {
  local u
  for u in "$@"; do
    echo loaded >"$MOCK_SYSCTL_STATE/loadstate.$u.socket"
    echo active >"$MOCK_SYSCTL_STATE/activestate.$u.socket"
    echo active >"$MOCK_SYSCTL_STATE/active.$u.socket"
  done
}
p_sock_state() { cat "$MOCK_SYSCTL_STATE/activestate.$1" 2>/dev/null || echo none; }

check "(p4) the mock fails a release older than socket activation while its socket is active" \
  bash -c 'd=$(mktemp -d) && mkdir -p "$d/state" "$d/rsi/releases/v1" && : >"$d/rsi/releases/v1/no_listen_fds" && ln -s releases/v1 "$d/rsi/current" &&
    echo loaded >"$d/state/loadstate.spawn-serve.socket" && echo active >"$d/state/activestate.spawn-serve.socket" &&
    ! MOCK_SYSCTL_STATE=$d/state MOCK_EVENTS_LOG=$d/log MOCK_RSI_DIR=$d/rsi "$1" --user restart --job-mode=ignore-requirements spawn-serve.service &&
    grep -qx "systemctl:addr-in-use:spawn-serve.service" "$d/log"; rc=$?; rm -rf "$d"; exit $rc' _ "$mock_bin/systemctl"
check "(p4) and a plain restart starts an installed, stopped socket again (Wants=)" \
  bash -c 'd=$(mktemp -d) && mkdir -p "$d/state" "$d/rsi/releases/v1" && : >"$d/rsi/releases/v1/no_listen_fds" && ln -s releases/v1 "$d/rsi/current" &&
    echo loaded >"$d/state/loadstate.spawn-serve.socket" && echo inactive >"$d/state/activestate.spawn-serve.socket" &&
    ! MOCK_SYSCTL_STATE=$d/state MOCK_EVENTS_LOG=$d/log MOCK_RSI_DIR=$d/rsi "$1" --user restart spawn-serve.service &&
    grep -qx "systemctl:wants-start:spawn-serve.socket" "$d/log"; rc=$?; rm -rf "$d"; exit $rc' _ "$mock_bin/systemctl"

# p4: manual --rollback with both sockets active.
rsi_p4="$scratch/rsi-p4"
rc=0
p_seed "$rsi_p4" "$p_units" || rc=$?
check "(p4) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p_sockets spawn-serve spawn-node-gateway
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p4" --role control-plane --rollback \
  --reason "drill with socket units holding the ports" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p4.out" 2>&1 || rc=$?
check "(p4) manual --rollback with active socket units exits 0, status rolled_back (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && [ "$(readlink "$2/current")" = "releases/v1" ] && jq -e ".status == \"rolled_back\"" "$2/upgrade-state.json" >/dev/null' _ "$rc" "$rsi_p4"
for p_unit in spawn-serve spawn-node-gateway; do
  check "(p4) $p_unit.socket stopped with $p_unit.service in one call, then the service restarted, no address in use" \
    bash -c 'awk -v stop="systemctl:stop:$2.socket $2.service" -v restart="systemctl:restart:$2.service" -v alone="systemctl:stop:$2.service" "
        \$0 == stop && !s { s = NR }
        \$0 == restart && !r { r = NR }
        \$0 == alone { a = 1 }
        END { exit !(s && r > s && !a) }" "$1" && ! grep -q "addr-in-use\|wants-start" "$1"' _ "$MOCK_EVENTS_LOG" "$p_unit"
  check "(p4) $p_unit.socket stays stopped after the rollback" [ "$(p_sock_state "$p_unit.socket")" = inactive ]
done
check "(p4) the rollback says it stopped the sockets, and how to keep them off" \
  bash -c 'grep -q "stopping spawn-serve.socket with spawn-serve.service so v1 can bind its listener itself" "$1" && grep -q "mask it until" "$1"' _ "$scratch/p4.out"

# p5: the watchdog's rollback with both sockets active.
rsi_p5="$scratch/rsi-p5"
rc=0
p_seed "$rsi_p5" "$p_units" || rc=$?
check "(p5) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p_sockets spawn-serve spawn-node-gateway
: >"$MOCK_EVENTS_LOG"
echo "v2" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
rc=0
SPAWN_STUB_FORBID_CALL=1 SPAWN_UPGRADE_NOW_EPOCH=1080 MOCK_UNIT_DIR=$p_units \
  bash "$watchdog_sh" --rsi-dir "$rsi_p5" --failure-threshold 1 --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p5.out" 2>&1 || rc=$?
check "(p5) the watchdog rolls back cleanly with active socket units" \
  bash -c '[ "$(readlink "$1/current")" = "releases/v1" ] && jq -e ".status == \"rolled_back\" and .current_version == \"v1\"" "$1/upgrade-state.json" >/dev/null' _ "$rsi_p5"
check "(p5) the watchdog stopped each socket with its service in one call, then restarted both, no address in use" \
  bash -c 'grep -qx "systemctl:stop:spawn-serve.socket spawn-serve.service" "$1" && grep -qx "systemctl:stop:spawn-node-gateway.socket spawn-node-gateway.service" "$1" &&
    grep -qx "systemctl:restart:spawn-serve.service" "$1" && grep -qx "systemctl:restart:spawn-node-gateway.service" "$1" && ! grep -q "addr-in-use\|wants-start" "$1"' _ "$MOCK_EVENTS_LOG"
check "(p5) both sockets stay stopped" \
  bash -c '[ "$1" = inactive ] && [ "$2" = inactive ]' _ "$(p_sock_state spawn-serve.socket)" "$(p_sock_state spawn-node-gateway.socket)"

# p6: a unit the owner stopped cleanly keeps its socket as it is; a masked
# or uninstalled socket is never stopped.
rsi_p6="$scratch/rsi-p6"
rc=0
p_seed "$rsi_p6" "$p_units" || rc=$?
check "(p6) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p_sockets spawn-serve spawn-node-gateway
echo masked >"$MOCK_SYSCTL_STATE/loadstate.spawn-core.socket"
for p_state in "activestate:inactive" "active:inactive" "substate:dead" "result:success"; do
  echo "${p_state#*:}" >"$MOCK_SYSCTL_STATE/${p_state%%:*}.spawn-node-gateway.service"
done
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p6" --role control-plane --rollback \
  --units spawn-serve.service,spawn-node-gateway.service,spawn-core.service \
  --reason "drill with a cleanly stopped gateway" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p6.out" 2>&1 || rc=$?
check "(p6) the rollback succeeds (got $rc) and stops spawn-serve.socket with spawn-serve.service" \
  bash -c '[ "$1" -eq 0 ] && grep -qx "systemctl:stop:spawn-serve.socket spawn-serve.service" "$2"' _ "$rc" "$MOCK_EVENTS_LOG"
check "(p6) the cleanly stopped gateway and its active socket are left as they are" \
  bash -c '! grep -q "spawn-node-gateway" "$1" && [ "$2" = active ]' _ "$MOCK_EVENTS_LOG" "$(p_sock_state spawn-node-gateway.socket)"
check "(p6) the masked spawn-core.socket is never stopped" \
  bash -c '! grep -q "spawn-core.socket" "$1"' _ "$MOCK_EVENTS_LOG"

# p7: a socket unit that does not stop fails the rollback, its unit not
# restarted.
rsi_p7="$scratch/rsi-p7"
rc=0
p_seed "$rsi_p7" "$p_units" || rc=$?
check "(p7) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p_sockets spawn-serve
: >"$MOCK_SYSCTL_STATE/fail_stop.spawn-serve.socket"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p7" --role control-plane --rollback \
  --reason "drill with a socket that does not stop" --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p7.out" 2>&1 || rc=$?
check "(p7) a failed socket stop fails the rollback and says why (got $rc)" \
  bash -c '[ "$1" -ne 0 ] && jq -e ".status == \"rollback_failed\" and (.reason | contains(\"systemctl stop spawn-serve.socket spawn-serve.service failed\"))" "$2/upgrade-state.json" >/dev/null' _ "$rc" "$rsi_p7"
check "(p7) the service is not restarted after the failed stop" \
  bash -c '! grep -q "systemctl:restart:spawn-serve.service" "$1"' _ "$MOCK_EVENTS_LOG"

# -----------------------------------------------------------------------------
# Scenario (p8): a rollback that fails partway. Units come back one at a
# time, so the gateway, rolled back before the failure, serves on v1; a
# unit a rollback stopped and has not brought back verified healthy is
# recorded in rollback-stopped-units, which keeps a retry (and --dry-run)
# from taking it for one its owner stopped; a retry that succeeds removes
# the record.
# -----------------------------------------------------------------------------
p_record=rollback-stopped-units
# p8a: both sockets active; spawn-serve.socket does not stop.
rsi_p8a="$scratch/rsi-p8a"
rc=0
p_seed "$rsi_p8a" "$p_units" || rc=$?
check "(p8a) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p_sockets spawn-node-gateway spawn-serve
: >"$MOCK_SYSCTL_STATE/fail_stop.spawn-serve.socket"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p8a" --role control-plane --rollback \
  --reason "drill with a socket that does not stop" --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p8a.out" 2>&1 || rc=$?
check "(p8a) the rollback fails at spawn-serve.socket (got $rc), status rollback_failed" \
  bash -c '[ "$1" -ne 0 ] && jq -e ".status == \"rollback_failed\"" "$2/upgrade-state.json" >/dev/null' _ "$rc" "$rsi_p8a"
check "(p8a) the gateway, before it, was stopped with its socket and serves again on v1" \
  bash -c 'grep -qx "systemctl:stop:spawn-node-gateway.socket spawn-node-gateway.service" "$1" &&
    grep -qx "systemctl:restart:spawn-node-gateway.service" "$1" &&
    [ "$(cat "$2/activestate.spawn-node-gateway.service")" = active ] && [ "$(basename "$(cat "$2/unitver.spawn-node-gateway.service")")" = v1 ]' \
  _ "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"
check "(p8a) spawn-serve is not restarted, and nothing found its address in use" \
  bash -c '! grep -q "systemctl:restart:spawn-serve.service" "$1" && ! grep -q "addr-in-use" "$1"' _ "$MOCK_EVENTS_LOG"
check "(p8a) the gateway stays recorded restarted (never verified healthy); spawn-serve, whose stop failed before touching it, is not recorded" \
  bash -c '[ "$(cat "$1/$2")" = "control-plane restarted spawn-node-gateway.service" ] && [ "$(stat -c %a "$1/$2")" = 644 ]' _ "$rsi_p8a" "$p_record"
rm -f "$MOCK_SYSCTL_STATE/fail_stop.spawn-serve.socket"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p8a" --role control-plane --rollback \
  --reason "retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p8a-retry.out" 2>&1 || rc=$?
check "(p8a) the retry rolls both units back to v1 (got $rc) and removes the record" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\" and .current_version == \"v1\"" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:stop:spawn-serve.socket spawn-serve.service" "$3" && grep -qx "systemctl:restart:spawn-serve.service" "$3" &&
    grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" && ! grep -q "addr-in-use" "$3" && [ ! -e "$2/$4" ]' \
  _ "$rc" "$rsi_p8a" "$MOCK_EVENTS_LOG" "$p_record"

# p8b: the gateway's stop succeeds and its restart fails: inactive, dead
# and successful, as an owner's stop leaves it, but recorded.
rsi_p8b="$scratch/rsi-p8b"
rc=0
p_seed "$rsi_p8b" "$p_units" || rc=$?
check "(p8b) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p_sockets spawn-node-gateway
: >"$MOCK_SYSCTL_STATE/fail_restart.spawn-node-gateway.service"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p8b" --role control-plane --rollback \
  --reason "drill with a restart that fails" --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p8b.out" 2>&1 || rc=$?
check "(p8b) the rollback fails at the gateway's restart (got $rc), the gateway left inactive/dead/success" \
  bash -c '[ "$1" -ne 0 ] && [ "$(cat "$2/activestate.spawn-node-gateway.service")/$(cat "$2/substate.spawn-node-gateway.service")/$(cat "$2/result.spawn-node-gateway.service")" = inactive/dead/success ]' \
  _ "$rc" "$MOCK_SYSCTL_STATE"
check "(p8b) rollback-stopped-units names spawn-node-gateway.service, stopped, for control-plane" grep -qx "control-plane stopped spawn-node-gateway.service" "$rsi_p8b/$p_record"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p8b" --role control-plane --rollback --dry-run \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p8b-dry.out" 2>&1 || rc=$?
check "(p8b) --rollback --dry-run still counts the gateway (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && grep -q "units=.*spawn-node-gateway.service" "$2"' _ "$rc" "$scratch/p8b-dry.out"
rm -f "$MOCK_SYSCTL_STATE/fail_restart.spawn-node-gateway.service"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p8b" --role control-plane --rollback \
  --reason "retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p8b-retry.out" 2>&1 || rc=$?
check "(p8b) the retry restarts both units on v1 (got $rc), rolled_back, the record removed" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\"" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" && grep -qx "systemctl:restart:spawn-serve.service" "$3" && [ ! -e "$2/$4" ]' \
  _ "$rc" "$rsi_p8b" "$MOCK_EVENTS_LOG" "$p_record"

# p8c: an upgrade after such a failed rollback restarts the gateway it
# left stopped (recorded, though not active) with the rest, and removes
# the record once the upgrade is active.
rsi_p8c="$scratch/rsi-p8c"
rc=0
p_seed "$rsi_p8c" "$p_units" || rc=$?
check "(p8c) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p_sockets spawn-node-gateway
: >"$MOCK_SYSCTL_STATE/fail_restart.spawn-node-gateway.service"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p8c" --role control-plane --rollback \
  --reason "drill with a restart that fails" --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p8c-rb.out" 2>&1 || rc=$?
check "(p8c) the rollback fails with the gateway recorded (got $rc)" \
  bash -c '[ "$1" -ne 0 ] && grep -qx "control-plane stopped spawn-node-gateway.service" "$2/rollback-stopped-units"' _ "$rc" "$rsi_p8c"
rm -f "$MOCK_SYSCTL_STATE/fail_restart.spawn-node-gateway.service"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=2000 MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p8c" --role control-plane --version v2 \
  --watch-window-secs 600 --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p8c-up.out" 2>&1 || rc=$?
check "(p8c) the upgrade restarts the recorded gateway too (got $rc), active, the record removed" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"active\" and .current_version == \"v2\"" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" && [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p8c" "$MOCK_EVENTS_LOG"

# -----------------------------------------------------------------------------
# Scenario (p9): the gateway's credential watcher. With spawn-node-gateway.socket
# installed, an active spawn-node-gateway.path is stopped with the socket and
# the service in one call (a credential written while it watches would start
# the service in an ordinary job, and the socket with it), and both stay
# stopped; with no socket installed, or a gateway its owner stopped, the
# watcher is left as it is; a watcher that does not stop fails the rollback.
# -----------------------------------------------------------------------------
# p9_run <name> <setup>: seed, run <setup> (a function), roll back; rc in rc.
p9_run() {
  local name=$1
  rc=0
  p_seed "$scratch/rsi-$name" "$p_units" || rc=$?
  check "($name) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
  "$2"
  : >"$MOCK_EVENTS_LOG"
  rc=0
  MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$scratch/rsi-$name" --role control-plane --rollback \
    --reason "drill with the gateway's watcher" --probe-retries 2 --probe-interval 0 \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/$name.out" 2>&1 || rc=$?
}
p_path_active() {
  echo loaded >"$MOCK_SYSCTL_STATE/loadstate.spawn-node-gateway.path"
  echo active >"$MOCK_SYSCTL_STATE/activestate.spawn-node-gateway.path"
  echo active >"$MOCK_SYSCTL_STATE/active.spawn-node-gateway.path"
}
p9a_setup() { p_sockets spawn-node-gateway; p_path_active; }
p9_run p9a p9a_setup
check "(p9a) the rollback succeeds (got $rc), the watcher, socket and gateway stopped in one call" \
  bash -c '[ "$1" -eq 0 ] && grep -qx "systemctl:stop:spawn-node-gateway.path spawn-node-gateway.socket spawn-node-gateway.service" "$2" &&
    [ "$(grep -c "^systemctl:stop:.*spawn-node-gateway" "$2")" -eq 1 ]' _ "$rc" "$MOCK_EVENTS_LOG"
check "(p9a) the watcher and the socket stay stopped, and the warning names the watcher" \
  bash -c '[ "$(cat "$1/activestate.spawn-node-gateway.path")" = inactive ] && [ "$(cat "$1/activestate.spawn-node-gateway.socket")" = inactive ] &&
    grep -q "stopping spawn-node-gateway.path and spawn-node-gateway.socket with spawn-node-gateway.service" "$2"' _ "$MOCK_SYSCTL_STATE" "$scratch/p9a.out"
"$mock_bin/systemctl" --user mock-credential-written spawn-node-gateway.service
check "(p9a) a credential written with the watcher stopped does not bring the socket back" \
  bash -c '! grep -q "path-start\|wants-start" "$1" && [ "$(cat "$2/activestate.spawn-node-gateway.socket")" = inactive ]' _ "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"
check "(p9a) the mock's control: with the watcher active, the same write starts the socket" \
  bash -c 'd=$(mktemp -d) && for f in loadstate.spawn-node-gateway.path:loaded active.spawn-node-gateway.path:active activestate.spawn-node-gateway.path:active loadstate.spawn-node-gateway.socket:loaded activestate.spawn-node-gateway.socket:inactive; do echo "${f#*:}" >"$d/${f%%:*}"; done &&
    MOCK_SYSCTL_STATE=$d MOCK_EVENTS_LOG=$d/log "$1" --user mock-credential-written spawn-node-gateway.service &&
    grep -qx "systemctl:wants-start:spawn-node-gateway.socket" "$d/log"; rc=$?; rm -rf "$d"; exit $rc' _ "$mock_bin/systemctl"

p9b_setup() {
  p_path_active
  echo loaded >"$MOCK_SYSCTL_STATE/loadstate.spawn-node-gateway.socket"
  echo inactive >"$MOCK_SYSCTL_STATE/activestate.spawn-node-gateway.socket"
  echo inactive >"$MOCK_SYSCTL_STATE/active.spawn-node-gateway.socket"
}
p9_run p9b p9b_setup
check "(p9b) an inactive installed socket with an active watcher: the watcher still stops with them, in one call (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && grep -qx "systemctl:stop:spawn-node-gateway.path spawn-node-gateway.socket spawn-node-gateway.service" "$2" &&
    [ "$(cat "$3/activestate.spawn-node-gateway.path")" = inactive ] && [ "$(cat "$3/activestate.spawn-node-gateway.socket")" = inactive ]' \
  _ "$rc" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"

for p_sock_load in not-found masked; do
  eval "p9c_setup() { p_path_active; echo $p_sock_load >\"\$MOCK_SYSCTL_STATE/loadstate.spawn-node-gateway.socket\"; }"
  p9_run "p9c-$p_sock_load" p9c_setup
  check "(p9c) with the socket $p_sock_load, the active watcher is left as it is (got $rc)" \
    bash -c '[ "$1" -eq 0 ] && ! grep -q "systemctl:stop:" "$2" && [ "$(cat "$3/activestate.spawn-node-gateway.path")" = active ] &&
      grep -qx "systemctl:restart:spawn-node-gateway.service" "$2"' _ "$rc" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"
done

p9d_setup() {
  p9a_setup
  for p_state in "activestate:inactive" "active:inactive" "substate:dead" "result:success"; do
    echo "${p_state#*:}" >"$MOCK_SYSCTL_STATE/${p_state%%:*}.spawn-node-gateway.service"
  done
}
p9_run p9d p9d_setup
check "(p9d) a gateway its owner stopped keeps its watcher and socket as they are (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && ! grep -q "spawn-node-gateway" "$2" &&
    [ "$(cat "$3/activestate.spawn-node-gateway.path")" = active ] && [ "$(cat "$3/activestate.spawn-node-gateway.socket")" = active ]' \
  _ "$rc" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"

p9e_setup() { p9a_setup; : >"$MOCK_SYSCTL_STATE/fail_stop.spawn-node-gateway.path"; }
p9_run p9e p9e_setup
check "(p9e) a watcher that does not stop fails the rollback (got $rc), the gateway not restarted" \
  bash -c '[ "$1" -ne 0 ] && jq -e ".status == \"rollback_failed\" and (.reason | contains(\"systemctl stop spawn-node-gateway.path spawn-node-gateway.socket spawn-node-gateway.service failed\"))" "$2/upgrade-state.json" >/dev/null &&
    ! grep -q "systemctl:restart:spawn-node-gateway.service" "$3"' _ "$rc" "$scratch/rsi-p9e" "$MOCK_EVENTS_LOG"
rm -f "$MOCK_SYSCTL_STATE/fail_stop.spawn-node-gateway.path"

# -----------------------------------------------------------------------------
# Scenario (p10): a run with --units removes from rollback-stopped-units only
# the units it restarted and verified healthy; the record and --units match
# by the canonical name (spawn-node-gateway is spawn-node-gateway.service).
# -----------------------------------------------------------------------------
# p10_fail_gateway <rsi>: seed v1 -> v2, then a rollback whose gateway
# restart fails, leaving spawn-node-gateway.service recorded.
p10_fail_gateway() {
  rc=0
  p_seed "$1" "$p_units" || rc=$?
  check "(p10) $(basename "$1"): v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
  p_sockets spawn-node-gateway
  : >"$MOCK_SYSCTL_STATE/fail_restart.spawn-node-gateway.service"
  rc=0
  MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$1" --role control-plane --rollback \
    --reason "drill with a restart that fails" --probe-retries 1 --probe-interval 0 \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/$(basename "$1")-rb.out" 2>&1 || rc=$?
  check "(p10) $(basename "$1"): the gateway's restart fails it (got $rc), the gateway recorded" \
    bash -c '[ "$1" -ne 0 ] && grep -qx "control-plane stopped spawn-node-gateway.service" "$2/rollback-stopped-units"' _ "$rc" "$1"
  rm -f "$MOCK_SYSCTL_STATE/fail_restart.spawn-node-gateway.service"
}

# p10a: then a rollback scoped to spawn-serve.service succeeds; the gateway
# stays recorded, and a full retry (no --units) brings it back.
rsi_p10a="$scratch/rsi-p10a"
p10_fail_gateway "$rsi_p10a"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p10a" --role control-plane --rollback --units spawn-serve.service \
  --reason "serve only" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p10a-serve.out" 2>&1 || rc=$?
check "(p10a) the --units spawn-serve.service rollback succeeds (got $rc), never touching the gateway" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\"" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:restart:spawn-serve.service" "$3" && ! grep -q "spawn-node-gateway" "$3"' _ "$rc" "$rsi_p10a" "$MOCK_EVENTS_LOG"
check "(p10a) and keeps spawn-node-gateway.service recorded, the only unit there" \
  bash -c '[ "$(cat "$1/rollback-stopped-units")" = "control-plane stopped spawn-node-gateway.service" ]' _ "$rsi_p10a"
check "(p10a) the gateway is still inactive/dead/success, as an owner's stop leaves it" \
  bash -c '[ "$(cat "$1/activestate.spawn-node-gateway.service")/$(cat "$1/substate.spawn-node-gateway.service")/$(cat "$1/result.spawn-node-gateway.service")" = inactive/dead/success ]' _ "$MOCK_SYSCTL_STATE"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p10a" --role control-plane --rollback \
  --reason "full retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p10a-full.out" 2>&1 || rc=$?
check "(p10a) a full retry (upgrade-state.json names only spawn-serve.service) restarts the recorded gateway on v1 (got $rc) and removes the record" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\"" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" &&
    [ "$(cat "$4/activestate.spawn-node-gateway.service")" = active ] && [ "$(basename "$(cat "$4/unitver.spawn-node-gateway.service")")" = v1 ] &&
    [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p10a" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"

# p10b: the same with a forward upgrade scoped to spawn-serve.service.
rsi_p10b="$scratch/rsi-p10b"
p10_fail_gateway "$rsi_p10b"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=2000 MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p10b" --role control-plane --version v2 \
  --units spawn-serve.service --watch-window-secs 600 --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p10b-up.out" 2>&1 || rc=$?
check "(p10b) the --units spawn-serve.service upgrade is active (got $rc), the gateway untouched and still recorded" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"active\"" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:restart:spawn-serve.service" "$3" && ! grep -q "spawn-node-gateway" "$3" &&
    [ "$(cat "$2/rollback-stopped-units")" = "control-plane stopped spawn-node-gateway.service" ]' _ "$rc" "$rsi_p10b" "$MOCK_EVENTS_LOG"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=2100 MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p10b" --role control-plane --version v2 \
  --watch-window-secs 600 --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p10b-full.out" 2>&1 || rc=$?
check "(p10b) a full upgrade then restarts the recorded gateway (got $rc) and removes the record" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"active\"" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" && [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p10b" "$MOCK_EVENTS_LOG"

# p10c: --units spawn-node-gateway (no suffix) is the recorded
# spawn-node-gateway.service: restarted, verified, the record removed.
rsi_p10c="$scratch/rsi-p10c"
p10_fail_gateway "$rsi_p10c"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p10c" --role control-plane --rollback --dry-run --units spawn-node-gateway \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p10c-dry.out" 2>&1 || rc=$?
check "(p10c) --rollback --dry-run --units spawn-node-gateway counts the recorded spawn-node-gateway.service (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && grep -q "units=spawn-node-gateway.service)" "$2"' _ "$rc" "$scratch/p10c-dry.out"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p10c" --role control-plane --rollback --units spawn-node-gateway \
  --reason "gateway only, short name" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p10c.out" 2>&1 || rc=$?
check "(p10c) the --units spawn-node-gateway rollback restarts spawn-node-gateway.service on v1 (got $rc) and removes its record" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\" and .units == [\"spawn-node-gateway.service\"]" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" && [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p10c" "$MOCK_EVENTS_LOG"
check "(p10c) the short name gets the gateway's HTTP probe too" grep -qx "curl:http://127.0.0.1:18096/" "$MOCK_EVENTS_LOG"

# p10d: a record written with a short name matches the canonical unit.
rsi_p10d="$scratch/rsi-p10d"
p10_fail_gateway "$rsi_p10d"
printf 'control-plane stopped spawn-node-gateway\n' >"$rsi_p10d/rollback-stopped-units"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p10d" --role control-plane --rollback --units spawn-node-gateway.service \
  --reason "short name in the record" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p10d.out" 2>&1 || rc=$?
check "(p10d) a record naming spawn-node-gateway keeps spawn-node-gateway.service from the owner-stopped filter (got $rc), and is removed" \
  bash -c '[ "$1" -eq 0 ] && grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" && [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p10d" "$MOCK_EVENTS_LOG"

# -----------------------------------------------------------------------------
# Scenario (p11): a socket or watcher whose LoadState cannot be read
# (systemctl show fails, or answers nothing) fails the rollback before the
# service restarts; it is never taken for not installed.
# -----------------------------------------------------------------------------
check "(p11) the mock's fail_show fails the query with no output" \
  bash -c 'd=$(mktemp -d) && : >"$d/fail_show.spawn-node-gateway.socket" &&
    out=$(MOCK_SYSCTL_STATE=$d MOCK_EVENTS_LOG=$d/log "$1" --user show -p LoadState --value spawn-node-gateway.socket); rc=$?;
    rm -rf "$d"; [ "$rc" -ne 0 ] && [ -z "$out" ]' _ "$mock_bin/systemctl"
p11a_setup() { p9a_setup; : >"$MOCK_SYSCTL_STATE/fail_show.spawn-node-gateway.socket"; }
p11b_setup() { p9a_setup; : >"$MOCK_SYSCTL_STATE/fail_show.spawn-node-gateway.path"; }
p11c_setup() { p9a_setup; : >"$MOCK_SYSCTL_STATE/loadstate.spawn-node-gateway.socket"; }
p11d_setup() { p9a_setup; : >"$MOCK_SYSCTL_STATE/loadstate.spawn-node-gateway.path"; }
for p11 in "p11a:socket:spawn-node-gateway.socket" "p11b:watcher:spawn-node-gateway.path" \
  "p11c:socket (empty LoadState):spawn-node-gateway.socket" "p11d:watcher (empty LoadState):spawn-node-gateway.path"; do
  p11_name=${p11%%:*} p11_rest=${p11#*:}
  p11_what=${p11_rest%%:*} p11_unit=${p11_rest#*:}
  p9_run "$p11_name" "${p11_name}_setup"
  check "($p11_name) a $p11_what lookup that fails fails the rollback (got $rc) and says which unit" \
    bash -c '[ "$1" -ne 0 ] && jq -e --arg u "$3" ".status == \"rollback_failed\" and (.reason | contains(\"cannot inspect \" + \$u))" "$2/upgrade-state.json" >/dev/null' \
    _ "$rc" "$scratch/rsi-$p11_name" "$p11_unit"
  check "($p11_name) nothing is stopped or restarted for the gateway, the watcher and socket left active" \
    bash -c '! grep -q "systemctl:stop:.*spawn-node-gateway\|systemctl:restart:spawn-node-gateway" "$1" &&
      [ "$(cat "$2/activestate.spawn-node-gateway.path")" = active ] && [ "$(cat "$2/activestate.spawn-node-gateway.socket")" = active ]' \
    _ "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"
  rm -f "$MOCK_SYSCTL_STATE/fail_show.spawn-node-gateway.socket" "$MOCK_SYSCTL_STATE/fail_show.spawn-node-gateway.path"
done

# -----------------------------------------------------------------------------
# Scenario (p12): rollback-stopped-units is scoped to the run's role. A
# control-plane rollback leaves spawn-node-gateway.service recorded; a
# worker-node run on the same host (its release without spawn-node-gateway,
# whose bin/ link activation removes) neither restarts nor removes it, with
# or without --units; the next control-plane run brings it back. And the
# other way round for a worker-node line.
# -----------------------------------------------------------------------------
p_record_is() { [ "$(cat "$1/rollback-stopped-units" 2>/dev/null)" = "$2" ]; }
# p_owner_stop <unit>: inactive, dead and successful, as its owner's stop.
p_owner_stop() {
  local p_state
  for p_state in "activestate:inactive" "active:inactive" "substate:dead" "result:success"; do
    echo "${p_state#*:}" >"$MOCK_SYSCTL_STATE/${p_state%%:*}.$1"
  done
}
rsi_p12="$scratch/rsi-p12"
p10_fail_gateway "$rsi_p12"
make_release "$rsi_p12" "w3" "worker-node" "none"
echo spawn-node-gateway >"$MOCK_SYSCTL_STATE/needs_bin.spawn-node-gateway.service"
check "(p12) the mock fails the gateway's start without its binary" \
  bash -c 'd=$(mktemp -d) && mkdir -p "$d/state" "$d/rsi/bin" && echo spawn-node-gateway >"$d/state/needs_bin.spawn-node-gateway.service" &&
    ! MOCK_SYSCTL_STATE=$d/state MOCK_EVENTS_LOG=$d/log MOCK_RSI_DIR=$d/rsi "$1" --user restart spawn-node-gateway.service &&
    grep -qx "systemctl:no-binary:spawn-node-gateway.service" "$d/log"; rc=$?; rm -rf "$d"; exit $rc' _ "$mock_bin/systemctl"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=3000 MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p12" --role worker-node --version w3 \
  --watch-window-secs 600 --probe-retries 2 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p12a.out" 2>&1 || rc=$?
check "(p12a) a full worker-node upgrade to a release without spawn-node-gateway is active (got $rc)" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"active\" and .current_version == \"w3\" and .role == \"worker-node\"" "$2/upgrade-state.json" >/dev/null &&
    [ ! -e "$2/bin/spawn-node-gateway" ] && [ ! -L "$2/bin/spawn-node-gateway" ]' _ "$rc" "$rsi_p12"
check "(p12a) it restarted the worker units and never touched spawn-node-gateway.service" \
  bash -c 'grep -qx "systemctl:restart:spawn-loop.service" "$1" && grep -qx "systemctl:restart:spawn-node.service" "$1" && ! grep -q "spawn-node-gateway" "$1"' _ "$MOCK_EVENTS_LOG"
check "(p12a) the control-plane line for spawn-node-gateway.service is kept" p_record_is "$rsi_p12" "control-plane stopped spawn-node-gateway.service"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p12" --role worker-node --rollback --units spawn-loop.service \
  --reason "worker subset" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p12b.out" 2>&1 || rc=$?
check "(p12b) a worker-node --rollback --units spawn-loop.service succeeds (got $rc), the gateway untouched, its line kept" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\"" "$2/upgrade-state.json" >/dev/null && ! grep -q "spawn-node-gateway" "$3"' _ "$rc" "$rsi_p12" "$MOCK_EVENTS_LOG"
check "(p12b) the control-plane line is still there" p_record_is "$rsi_p12" "control-plane stopped spawn-node-gateway.service"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=3100 MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p12" --role control-plane --version v2 \
  --watch-window-secs 600 --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p12c.out" 2>&1 || rc=$?
check "(p12c) the next control-plane run restarts the recorded gateway (got $rc) and removes its line" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"active\" and .role == \"control-plane\"" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" && ! grep -q "no-binary" "$3" && [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p12" "$MOCK_EVENTS_LOG"
# p12d: the other way round: a worker-node line survives a control-plane run.
printf 'worker-node stopped spawn-node.service\n' >"$rsi_p12/rollback-stopped-units"
for p_state in "activestate:inactive" "active:inactive" "substate:dead" "result:success"; do
  echo "${p_state#*:}" >"$MOCK_SYSCTL_STATE/${p_state%%:*}.spawn-node.service"
done
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=3200 MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p12" --role control-plane --version v2 \
  --watch-window-secs 600 --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p12d.out" 2>&1 || rc=$?
check "(p12d) a full control-plane run (got $rc) never touches the worker-node line's spawn-node.service, and keeps the line" \
  bash -c '[ "$1" -eq 0 ] && ! grep -q "spawn-node.service" "$2"' _ "$rc" "$MOCK_EVENTS_LOG"
check "(p12d) the worker-node line is still there" p_record_is "$rsi_p12" "worker-node stopped spawn-node.service"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=3300 MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p12" --role worker-node --version w3 \
  --watch-window-secs 600 --probe-retries 2 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p12e.out" 2>&1 || rc=$?
check "(p12e) the next worker-node run brings spawn-node.service back (got $rc) and removes the line" \
  bash -c '[ "$1" -eq 0 ] && grep -qx "systemctl:restart:spawn-node.service" "$3" && ! grep -q "spawn-node-gateway" "$3" && [ ! -e "$2/rollback-stopped-units" ]' \
  _ "$rc" "$rsi_p12" "$MOCK_EVENTS_LOG"
# p12f/p12g: the same unit recorded for the other role. A worker-node line
# for spawn-node-gateway.service (a worker-node rollback given it in
# --units) is not control-plane's: a control-plane run leaves the gateway
# its owner stopped as it is, and restarting it while active does not
# remove that line.
printf 'worker-node stopped spawn-node-gateway.service\n' >"$rsi_p12/rollback-stopped-units"
p_owner_stop spawn-node-gateway.service
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=3400 MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p12" --role control-plane --version v2 \
  --watch-window-secs 600 --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p12f.out" 2>&1 || rc=$?
check "(p12f) a control-plane run (got $rc) leaves the owner-stopped gateway, recorded only for worker-node, as it is" \
  bash -c '[ "$1" -eq 0 ] && ! grep -q "systemctl:restart:spawn-node-gateway" "$2"' _ "$rc" "$MOCK_EVENTS_LOG"
check "(p12f) the worker-node line is kept" p_record_is "$rsi_p12" "worker-node stopped spawn-node-gateway.service"
rm -f "$MOCK_SYSCTL_STATE/activestate.spawn-node-gateway.service" "$MOCK_SYSCTL_STATE/active.spawn-node-gateway.service" \
  "$MOCK_SYSCTL_STATE/substate.spawn-node-gateway.service" "$MOCK_SYSCTL_STATE/result.spawn-node-gateway.service"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=3500 MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p12" --role control-plane --version v2 \
  --watch-window-secs 600 --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p12g.out" 2>&1 || rc=$?
check "(p12g) a control-plane run restarting the active gateway (got $rc) keeps the worker-node line for it" \
  bash -c '[ "$1" -eq 0 ] && grep -qx "systemctl:restart:spawn-node-gateway.service" "$2"' _ "$rc" "$MOCK_EVENTS_LOG"
check "(p12g) the worker-node line is still there" p_record_is "$rsi_p12" "worker-node stopped spawn-node-gateway.service"

# -----------------------------------------------------------------------------
# Scenario (p13): after a rollback that failed partway (as (p8a): the
# gateway restarted on v1, spawn-serve.socket refusing to stop, so
# spawn-serve still runs, unrecorded), a unit the rollback restarted is an
# ordinary unit again: stopped cleanly by its owner it is left stopped and
# forgotten, crashed it is brought back.
# -----------------------------------------------------------------------------
# p13_partial <rsi>: (p8a)'s failed rollback; then spawn-serve.socket stops.
p13_partial() {
  rc=0
  p_seed "$1" "$p_units" || rc=$?
  check "(p13) $(basename "$1"): v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
  p_sockets spawn-node-gateway spawn-serve
  : >"$MOCK_SYSCTL_STATE/fail_stop.spawn-serve.socket"
  rc=0
  MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$1" --role control-plane --rollback \
    --reason "drill with a socket that does not stop" --probe-retries 1 --probe-interval 0 \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/$(basename "$1")-rb.out" 2>&1 || rc=$?
  check "(p13) $(basename "$1"): the rollback fails (got $rc): the gateway recorded restarted, spawn-serve (still running) not recorded" \
    bash -c '[ "$1" -ne 0 ] && [ "$(cat "$2/rollback-stopped-units")" = "control-plane restarted spawn-node-gateway.service" ]' _ "$rc" "$1"
  rm -f "$MOCK_SYSCTL_STATE/fail_stop.spawn-serve.socket"
}
# p13a: the owner stops the restarted gateway cleanly; a retry leaves it.
rsi_p13a="$scratch/rsi-p13a"
p13_partial "$rsi_p13a"
p_owner_stop spawn-node-gateway.service
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p13a" --role control-plane --rollback --dry-run \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p13a-dry.out" 2>&1 || rc=$?
check "(p13a) --rollback --dry-run counts spawn-serve.service only (got $rc), and changes no record" \
  bash -c '[ "$1" -eq 0 ] && grep -q "units=spawn-serve.service)" "$2" && grep -qx "control-plane restarted spawn-node-gateway.service" "$3/rollback-stopped-units"' \
  _ "$rc" "$scratch/p13a-dry.out" "$rsi_p13a"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p13a" --role control-plane --rollback \
  --reason "retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p13a.out" 2>&1 || rc=$?
check "(p13a) the retry succeeds (got $rc), rolling spawn-serve back with its socket" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\"" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:stop:spawn-serve.socket spawn-serve.service" "$3" && grep -qx "systemctl:restart:spawn-serve.service" "$3"' _ "$rc" "$rsi_p13a" "$MOCK_EVENTS_LOG"
check "(p13a) the gateway its owner stopped is left stopped, said, and the record removed" \
  bash -c '! grep -q "systemctl:restart:spawn-node-gateway" "$1" && [ "$(cat "$2/activestate.spawn-node-gateway.service")" = inactive ] &&
    grep -q "spawn-node-gateway.service was restarted after a rollback stopped it, and stopped cleanly since" "$3" && [ ! -e "$4/rollback-stopped-units" ]' \
  _ "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE" "$scratch/p13a.out" "$rsi_p13a"
# p13b: the restarted gateway crashed; a retry brings it back.
rsi_p13b="$scratch/rsi-p13b"
p13_partial "$rsi_p13b"
for p_state in "activestate:failed" "active:failed" "substate:failed" "result:exit-code"; do
  echo "${p_state#*:}" >"$MOCK_SYSCTL_STATE/${p_state%%:*}.spawn-node-gateway.service"
done
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p13b" --role control-plane --rollback \
  --reason "retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p13b.out" 2>&1 || rc=$?
check "(p13b) after the restarted gateway crashed, the retry brings back both (got $rc) and removes the record" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\"" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" && grep -qx "systemctl:restart:spawn-serve.service" "$3" &&
    [ "$(cat "$4/activestate.spawn-node-gateway.service")" = active ] && [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p13b" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"
# p13c: the owner stops the restarted gateway cleanly; the next upgrade
# leaves it, and brings back spawn-serve.
rsi_p13c="$scratch/rsi-p13c"
p13_partial "$rsi_p13c"
p_owner_stop spawn-node-gateway.service
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=2000 MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p13c" --role control-plane --version v2 \
  --watch-window-secs 600 --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p13c.out" 2>&1 || rc=$?
check "(p13c) the next upgrade is active (got $rc): spawn-serve restarted, the owner-stopped gateway left, the record removed" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"active\"" "$2/upgrade-state.json" >/dev/null &&
    grep -qx "systemctl:restart:spawn-serve.service" "$3" && ! grep -q "systemctl:restart:spawn-node-gateway" "$3" && [ ! -e "$2/rollback-stopped-units" ]' \
  _ "$rc" "$rsi_p13c" "$MOCK_EVENTS_LOG"

# p13d: the restarted gateway crashed (not active, so not selected as an
# active unit); the next upgrade still brings it back.
rsi_p13d="$scratch/rsi-p13d"
p13_partial "$rsi_p13d"
for p_state in "activestate:failed" "active:failed" "substate:failed" "result:exit-code"; do
  echo "${p_state#*:}" >"$MOCK_SYSCTL_STATE/${p_state%%:*}.spawn-node-gateway.service"
done
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=2000 MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p13d" --role control-plane --version v2 \
  --units spawn-node-gateway.service --watch-window-secs 600 --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p13d.out" 2>&1 || rc=$?
check "(p13d) an upgrade with --units spawn-node-gateway.service restarts the crashed gateway (got $rc), leaves spawn-serve, and removes the record" \
  bash -c '[ "$1" -eq 0 ] && grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" && ! grep -q "spawn-serve" "$3" &&
    [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p13d" "$MOCK_EVENTS_LOG"

# -----------------------------------------------------------------------------
# Scenario (p14): a stop that fails, or is interrupted. The rollback records
# a unit stopping before its stop and stopped once it is stopped. A stop
# call that fails before touching the service (it still runs) leaves no
# line, so an owner's clean stop afterwards is respected; one that stopped
# the service and failed on another unit (a partial stop) leaves it
# stopped, and a retry brings it back. A stopping line left by a killed
# run counts as down while the unit does not run, and is dropped once it
# runs.
# -----------------------------------------------------------------------------
# p14a: the gateway's stop call fails, nothing stopped; then its owner
# stops it cleanly; the retry leaves it.
rsi_p14a="$scratch/rsi-p14a"
rc=0
p_seed "$rsi_p14a" "$p_units" || rc=$?
check "(p14a) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p_sockets spawn-node-gateway
: >"$MOCK_SYSCTL_STATE/fail_stop.spawn-node-gateway.socket"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p14a" --role control-plane --rollback \
  --reason "drill with a stop systemd refuses" --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p14a-rb.out" 2>&1 || rc=$?
check "(p14a) the refused stop fails the rollback (got $rc); the gateway still runs and is not recorded" \
  bash -c '[ "$1" -ne 0 ] && grep -qx "systemctl:stop:spawn-node-gateway.socket spawn-node-gateway.service" "$3" &&
    [ "$(cat "$4/activestate.spawn-node-gateway.service" 2>/dev/null || echo active)" = active ] && ! grep -qs "spawn-node-gateway" "$2/rollback-stopped-units"' \
  _ "$rc" "$rsi_p14a" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"
rm -f "$MOCK_SYSCTL_STATE/fail_stop.spawn-node-gateway.socket"
p_owner_stop spawn-node-gateway.service
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p14a" --role control-plane --rollback \
  --reason "retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p14a.out" 2>&1 || rc=$?
check "(p14a) the retry succeeds (got $rc), restarts spawn-serve, and leaves the gateway its owner stopped" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\"" "$2/upgrade-state.json" >/dev/null && grep -qx "systemctl:restart:spawn-serve.service" "$3" &&
    ! grep -q "systemctl:restart:spawn-node-gateway" "$3" && [ "$(cat "$4/activestate.spawn-node-gateway.service")" = inactive ] && [ ! -e "$2/rollback-stopped-units" ]' \
  _ "$rc" "$rsi_p14a" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"
# p14b: a partial stop: the gateway and its socket stop, its watcher does
# not, and the call fails; the retry brings the gateway back.
rsi_p14b="$scratch/rsi-p14b"
rc=0
p_seed "$rsi_p14b" "$p_units" || rc=$?
check "(p14b) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p9a_setup
: >"$MOCK_SYSCTL_STATE/partial_stop_fail.spawn-node-gateway.path"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p14b" --role control-plane --rollback \
  --reason "drill with a partial stop" --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p14b-rb.out" 2>&1 || rc=$?
check "(p14b) the partial stop fails the rollback (got $rc), the gateway stopped and recorded stopped" \
  bash -c '[ "$1" -ne 0 ] && [ "$(cat "$3/activestate.spawn-node-gateway.service")" = inactive ] && [ "$(cat "$3/activestate.spawn-node-gateway.path")" = active ] &&
    [ "$(cat "$2/rollback-stopped-units")" = "control-plane stopped spawn-node-gateway.service" ]' _ "$rc" "$rsi_p14b" "$MOCK_SYSCTL_STATE"
rm -f "$MOCK_SYSCTL_STATE/partial_stop_fail.spawn-node-gateway.path"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p14b" --role control-plane --rollback \
  --reason "retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p14b.out" 2>&1 || rc=$?
check "(p14b) the retry brings the gateway back on v1 (got $rc) and removes the record" \
  bash -c '[ "$1" -eq 0 ] && grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" &&
    [ "$(cat "$4/activestate.spawn-node-gateway.service")" = active ] && [ "$(basename "$(cat "$4/unitver.spawn-node-gateway.service")")" = v1 ] && [ ! -e "$2/rollback-stopped-units" ]' \
  _ "$rc" "$rsi_p14b" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"
# p14c: a stopping line a killed run left, the gateway down: brought back.
rsi_p14c="$scratch/rsi-p14c"
rc=0
p_seed "$rsi_p14c" "$p_units" || rc=$?
check "(p14c) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
printf 'control-plane stopping spawn-node-gateway.service\n' >"$rsi_p14c/rollback-stopped-units"
p_owner_stop spawn-node-gateway.service
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p14c" --role control-plane --rollback \
  --reason "after a killed rollback" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p14c.out" 2>&1 || rc=$?
check "(p14c) a stopping line with the gateway down: the rollback brings it back (got $rc) and removes the record" \
  bash -c '[ "$1" -eq 0 ] && grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" && [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p14c" "$MOCK_EVENTS_LOG"
# p14d: a stopping line, the gateway running: the stop never took effect;
# the line is dropped, even by a run that leaves the gateway out.
rsi_p14d="$scratch/rsi-p14d"
rc=0
p_seed "$rsi_p14d" "$p_units" || rc=$?
check "(p14d) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
printf 'control-plane stopping spawn-node-gateway.service\n' >"$rsi_p14d/rollback-stopped-units"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p14d" --role control-plane --rollback --units spawn-serve.service \
  --reason "after a killed rollback" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p14d.out" 2>&1 || rc=$?
check "(p14d) a stopping line with the gateway running is dropped, said (got $rc), the gateway untouched" \
  bash -c '[ "$1" -eq 0 ] && [ ! -e "$2/rollback-stopped-units" ] && grep -q "spawn-node-gateway.service runs; the rollback.s stop of it never took effect" "$4" &&
    ! grep -q "spawn-node-gateway" "$3"' _ "$rc" "$rsi_p14d" "$MOCK_EVENTS_LOG" "$scratch/p14d.out"
# p14e: a rollback killed at the gateway's stop, before it stopped: the
# line says stopping, the gateway runs; the next run drops the line, so its
# owner's clean stop afterwards is respected.
rsi_p14e="$scratch/rsi-p14e"
rc=0
p_seed "$rsi_p14e" "$p_units" || rc=$?
check "(p14e) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p_sockets spawn-node-gateway
: >"$MOCK_SYSCTL_STATE/kill_run_on_stop.spawn-node-gateway.service"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units setsid -w bash "$upgrade_sh" --rsi-dir "$rsi_p14e" --role control-plane --rollback \
  --reason "drill killed at a stop" --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p14e-rb.out" 2>&1 || rc=$?
check "(p14e) the rollback is killed at the gateway's stop (got $rc): recorded stopping, the gateway running" \
  bash -c '[ "$1" -eq 137 ] && [ "$(cat "$2/rollback-stopped-units")" = "control-plane stopping spawn-node-gateway.service" ] &&
    [ "$(cat "$3/activestate.spawn-node-gateway.service" 2>/dev/null || echo active)" = active ]' _ "$rc" "$rsi_p14e" "$MOCK_SYSCTL_STATE"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p14e" --role control-plane --rollback --units spawn-serve.service \
  --reason "serve only" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p14e-serve.out" 2>&1 || rc=$?
check "(p14e) the next run (got $rc) drops the stopping line of the running gateway" \
  bash -c '[ "$1" -eq 0 ] && [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p14e"
p_owner_stop spawn-node-gateway.service
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p14e" --role control-plane --rollback \
  --reason "full retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p14e.out" 2>&1 || rc=$?
check "(p14e) then its owner stops the gateway cleanly; a full retry (got $rc) leaves it stopped" \
  bash -c '[ "$1" -eq 0 ] && ! grep -q "systemctl:restart:spawn-node-gateway" "$2"' _ "$rc" "$MOCK_EVENTS_LOG"

# -----------------------------------------------------------------------------
# Scenario (p15): an upgrade restarting a unit a rollback left down records
# it restarted as soon as its restart succeeds. Killed before it finishes
# (at the next unit's restart), its owner then stopping the gateway
# cleanly, a retry leaves the gateway stopped.
# -----------------------------------------------------------------------------
rsi_p15="$scratch/rsi-p15"
p10_fail_gateway "$rsi_p15"
: >"$MOCK_SYSCTL_STATE/kill_run_on_restart.spawn-serve.service"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=2000 MOCK_UNIT_DIR=$p_units setsid -w bash "$upgrade_sh" --rsi-dir "$rsi_p15" --role control-plane --version v2 \
  --watch-window-secs 600 --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p15-up.out" 2>&1 || rc=$?
check "(p15) the upgrade is killed (got $rc) after restarting the gateway, at spawn-serve's restart" \
  bash -c '[ "$1" -eq 137 ] && grep -qx "systemctl:restart:spawn-node-gateway.service" "$2" && grep -qx "systemctl:restart:spawn-serve.service" "$2" &&
    jq -e ".status == \"trial_prepared\"" "$3/upgrade-state.json" >/dev/null' _ "$rc" "$MOCK_EVENTS_LOG" "$rsi_p15"
check "(p15) the gateway, restarted, is recorded restarted" p_record_is "$rsi_p15" "control-plane restarted spawn-node-gateway.service"
rm -f "$MOCK_SYSCTL_STATE/kill_run_on_restart.spawn-serve.service"
p_owner_stop spawn-node-gateway.service
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p15" --role control-plane --rollback \
  --reason "after a killed upgrade" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p15.out" 2>&1 || rc=$?
check "(p15) the retry succeeds (got $rc), leaves the gateway its owner stopped, and removes the record" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\"" "$2/upgrade-state.json" >/dev/null && grep -qx "systemctl:restart:spawn-serve.service" "$3" &&
    ! grep -q "systemctl:restart:spawn-node-gateway" "$3" && [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p15" "$MOCK_EVENTS_LOG"

# -----------------------------------------------------------------------------
# Scenario (p16): what a failed stop call records. It records stopped only
# for a unit that ran before the call and, read again after it, does not
# run; a unit that did not run before (crashed) or still runs gets back the
# line it had (none, or restarted); a reading that fails leaves stopping,
# which the next run settles. A stopped unit its owner started is recorded
# restarted by the next run, so its owner's later clean stop is respected.
# -----------------------------------------------------------------------------
# p_crash <unit>: failed, exit-code, as a crash leaves it.
p_crash() {
  local p_state
  for p_state in "activestate:failed" "active:failed" "substate:failed" "result:exit-code"; do
    echo "${p_state#*:}" >"$MOCK_SYSCTL_STATE/${p_state%%:*}.$1"
  done
}
# p_owner_start <unit>: active and running, as its owner's start.
p_owner_start() {
  local p_state
  for p_state in "activestate:active" "active:active" "substate:running" "result:success"; do
    echo "${p_state#*:}" >"$MOCK_SYSCTL_STATE/${p_state%%:*}.$1"
  done
}
# p16a: the gateway crashed (its socket active); the stop call fails, nothing
# stopped. Not down from the rollback: no line. Its owner then stops it
# cleanly (reset-failed); the retry leaves it.
rsi_p16a="$scratch/rsi-p16a"
rc=0
p_seed "$rsi_p16a" "$p_units" || rc=$?
check "(p16a) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p_sockets spawn-node-gateway
p_crash spawn-node-gateway.service
: >"$MOCK_SYSCTL_STATE/fail_stop.spawn-node-gateway.socket"
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p16a" --role control-plane --rollback \
  --reason "drill with a crashed gateway whose stop fails" --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p16a-rb.out" 2>&1 || rc=$?
check "(p16a) the failed stop of the crashed gateway fails the rollback (got $rc), and records no line for it" \
  bash -c '[ "$1" -ne 0 ] && grep -qx "systemctl:stop:spawn-node-gateway.socket spawn-node-gateway.service" "$3" &&
    ! grep -qs "spawn-node-gateway" "$2/rollback-stopped-units"' _ "$rc" "$rsi_p16a" "$MOCK_EVENTS_LOG"
rm -f "$MOCK_SYSCTL_STATE/fail_stop.spawn-node-gateway.socket"
p_owner_stop spawn-node-gateway.service
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p16a" --role control-plane --rollback \
  --reason "retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p16a.out" 2>&1 || rc=$?
check "(p16a) its owner stops it cleanly; the retry (got $rc) restarts spawn-serve, leaves the gateway, removes the record" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status == \"rolled_back\"" "$2/upgrade-state.json" >/dev/null && grep -qx "systemctl:restart:spawn-serve.service" "$3" &&
    ! grep -q "systemctl:restart:spawn-node-gateway" "$3" && [ "$(cat "$4/activestate.spawn-node-gateway.service")" = inactive ] && [ ! -e "$2/rollback-stopped-units" ]' \
  _ "$rc" "$rsi_p16a" "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE"
# p16b: the gateway recorded restarted (an earlier rollback's) and running;
# its stop call is refused: the restarted line is back; it crashes, and the
# retry brings it back.
rsi_p16b="$scratch/rsi-p16b"
rc=0
p_seed "$rsi_p16b" "$p_units" || rc=$?
check "(p16b) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
printf 'control-plane restarted spawn-node-gateway.service\n' >"$rsi_p16b/rollback-stopped-units"
p_sockets spawn-node-gateway
: >"$MOCK_SYSCTL_STATE/fail_stop.spawn-node-gateway.socket"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p16b" --role control-plane --rollback \
  --reason "drill with a stop systemd refuses" --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p16b-rb.out" 2>&1 || rc=$?
check "(p16b) the refused stop fails the rollback (got $rc), and the gateway's restarted line is back" \
  bash -c '[ "$1" -ne 0 ] && [ "$(cat "$2/rollback-stopped-units")" = "control-plane restarted spawn-node-gateway.service" ]' _ "$rc" "$rsi_p16b"
rm -f "$MOCK_SYSCTL_STATE/fail_stop.spawn-node-gateway.socket"
p_crash spawn-node-gateway.service
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p16b" --role control-plane --rollback \
  --reason "retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p16b.out" 2>&1 || rc=$?
check "(p16b) the gateway crashed; the retry brings it back (got $rc) and removes the record" \
  bash -c '[ "$1" -eq 0 ] && grep -qx "systemctl:restart:spawn-node-gateway.service" "$3" && [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p16b" "$MOCK_EVENTS_LOG"
# p16c: the gateway running; its stop call fails, and its ActiveState
# cannot be read after: left stopping. Once readable and running, the next
# run drops the line; its owner then stops it cleanly; a full retry leaves it.
rsi_p16c="$scratch/rsi-p16c"
rc=0
p_seed "$rsi_p16c" "$p_units" || rc=$?
check "(p16c) v1 -> v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
p_sockets spawn-node-gateway
: >"$MOCK_SYSCTL_STATE/fail_stop.spawn-node-gateway.socket"
: >"$MOCK_SYSCTL_STATE/fail_show_after_stop.spawn-node-gateway.service"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p16c" --role control-plane --rollback \
  --reason "drill with a stop that fails, then a query that fails" --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p16c-rb.out" 2>&1 || rc=$?
check "(p16c) the failed stop, its outcome unreadable, fails the rollback (got $rc) and leaves the gateway stopping" \
  bash -c '[ "$1" -ne 0 ] && [ "$(cat "$2/rollback-stopped-units")" = "control-plane stopping spawn-node-gateway.service" ]' _ "$rc" "$rsi_p16c"
rm -f "$MOCK_SYSCTL_STATE/fail_stop.spawn-node-gateway.socket" "$MOCK_SYSCTL_STATE/fail_show.spawn-node-gateway.service"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p16c" --role control-plane --rollback --units spawn-serve.service \
  --reason "serve only" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p16c-serve.out" 2>&1 || rc=$?
check "(p16c) the next run (got $rc) drops the stopping line of the running gateway" \
  bash -c '[ "$1" -eq 0 ] && [ ! -e "$2/rollback-stopped-units" ]' _ "$rc" "$rsi_p16c"
p_owner_stop spawn-node-gateway.service
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p16c" --role control-plane --rollback \
  --reason "full retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p16c.out" 2>&1 || rc=$?
check "(p16c) then its owner stops the gateway cleanly; a full retry (got $rc) leaves it stopped" \
  bash -c '[ "$1" -eq 0 ] && ! grep -q "systemctl:restart:spawn-node-gateway" "$2"' _ "$rc" "$MOCK_EVENTS_LOG"
# p16d: the gateway recorded stopped (its restart failed); its owner starts
# it: the next run records it restarted; its owner then stops it cleanly,
# and a full retry leaves it.
rsi_p16d="$scratch/rsi-p16d"
p10_fail_gateway "$rsi_p16d"
p_owner_start spawn-node-gateway.service
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p16d" --role control-plane --rollback --units spawn-serve.service \
  --reason "serve only" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p16d-serve.out" 2>&1 || rc=$?
check "(p16d) its owner started the stopped gateway; the next run (got $rc) records it restarted, and says so" \
  bash -c '[ "$1" -eq 0 ] && [ "$(cat "$2/rollback-stopped-units")" = "control-plane restarted spawn-node-gateway.service" ] &&
    grep -q "spawn-node-gateway.service runs again since a rollback stopped it; recorded restarted" "$3"' _ "$rc" "$rsi_p16d" "$scratch/p16d-serve.out"
p_owner_stop spawn-node-gateway.service
: >"$MOCK_EVENTS_LOG"
rc=0
MOCK_UNIT_DIR=$p_units bash "$upgrade_sh" --rsi-dir "$rsi_p16d" --role control-plane --rollback \
  --reason "full retry" --probe-retries 2 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/p16d.out" 2>&1 || rc=$?
check "(p16d) then its owner stops it cleanly; a full retry (got $rc) leaves it stopped and removes the record" \
  bash -c '[ "$1" -eq 0 ] && ! grep -q "systemctl:restart:spawn-node-gateway" "$2" && [ ! -e "$3/rollback-stopped-units" ]' _ "$rc" "$MOCK_EVENTS_LOG" "$rsi_p16d"

# -----------------------------------------------------------------------------
# Scenario (q): symmetric deploy.finished recording + fail-closed Feature Map
# contract probe (self-upgrade.sh --verify-feature-contract / --serve-token-file)
# -----------------------------------------------------------------------------
# Distinct valid 40-hex heads per release so the tests can prove WHICH tag's
# head was recorded and that the contract compares the active release head.
Q_HEAD_V1=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
Q_HEAD_V2=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
Q_HEAD_BAD=cccccccccccccccccccccccccccccccccccccccc
Q_DSN_CANARY='postgres://qowner:CANARY_Q_DSN_PW_7f3a@db.q.internal:5432/spawn?sslmode=disable'
Q_TOKEN_CANARY='CANARY_Q_SERVE_TOKEN_0123456789abcdef'
Q_INLINE_TOKEN='CANARY_Q_INLINE_TOKEN_fedcba9876543210'

# add_feature_landings <release-dir> <40-hex head>: ship a release-bound
# feature-landings.json and rehash SHA256SUMS so verify_release accepts it.
add_feature_landings() {
  local rdir=$1 head=$2
  printf '{"schema_version":1,"head":"%s","cards":[{"id":"q-card"}]}\n' "$head" >"$rdir/feature-landings.json"
  chmod 0644 "$rdir/feature-landings.json"
  rehash_release "$rdir"
}

# A spawn.env-style token file (the real fleet points --serve-token-file at
# ~/.local/share/spawn-rsi/spawn.env); the probe must extract only the token
# and never source the file.
cat >"$scratch/q-spawn.env" <<EOF
# managed by spawn; test fixture only
SPAWN_SERVE_TOKEN=$Q_TOKEN_CANARY
SPAWN_DATABASE_URL=$Q_DSN_CANARY
SPAWN_OTHER_KEEP=visible
EOF
chmod 0600 "$scratch/q-spawn.env"
printf '%s\n' 'CANARY_Q_RAW_TOKEN_9999' >"$scratch/q-raw.token"
chmod 0600 "$scratch/q-raw.token"

# (q0) Unit-level token loading: env-file extraction, raw-file fallback, and
# inline precedence — without sourcing the credential file.
check "(q0) load_serve_token parses spawn.env, raw file, and inline precedence" \
  bash -c '
    set -euo pipefail
    # shellcheck source=deploy/self-upgrade.sh
    . "$1/deploy/self-upgrade.sh"
    serve_token=""
    serve_token_file="$2/q-spawn.env"
    [ "$(load_serve_token)" = "'"$Q_TOKEN_CANARY"'" ]
    serve_token_file="$2/q-raw.token"
    [ "$(load_serve_token)" = "CANARY_Q_RAW_TOKEN_9999" ]
    serve_token="'"$Q_INLINE_TOKEN"'"
    serve_token_file="$2/q-spawn.env"
    [ "$(load_serve_token)" = "'"$Q_INLINE_TOKEN"'" ]
    feature_contract_enabled
  ' _ "$repo" "$scratch"

# (q1) Positive contract PASS with the flag + token file + DSN: upgrade exits 0,
# the v2 head is recorded as deploy.finished exactly once AFTER the contract
# curls, no rollback, and the token never reaches argv or any artifact.
rsi_q1="$scratch/rsi-q1"
seed_initial_v1 "$rsi_q1" "control-plane"
add_feature_landings "$rsi_q1/releases/v1" "$Q_HEAD_V1"
make_release "$rsi_q1" "v2" "control-plane" "dir"
add_feature_landings "$rsi_q1/releases/v2" "$Q_HEAD_V2"
export MOCK_RSI_DIR="$rsi_q1"
rm -f "$MOCK_SYSCTL_STATE"/*
: >"$MOCK_EVENTS_LOG"
: >"$MOCK_CURL_ARGV_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=8000 \
SPAWN_DATABASE_URL="$Q_DSN_CANARY" \
  bash "$upgrade_sh" --rsi-dir "$rsi_q1" --role control-plane --version v2 \
  --verify-feature-contract --serve-token-file "$scratch/q-spawn.env" \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/q1.out" 2>"$scratch/q1.err" || rc=$?
check "(q1) feature contract PASS upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(q1) current -> releases/v2 and state active" \
  bash -c '[ "$(readlink "$1/current")" = "releases/v2" ] && jq -e ".status==\"active\" and .current_version==\"v2\"" "$1/upgrade-state.json" >/dev/null' _ "$rsi_q1"
check "(q1) contract verified line printed" grep -q "feature contract verified" "$scratch/q1.out"
check "(q1) both contract endpoints were fetched" \
  bash -c 'grep -qx "curl:http://127.0.0.1:8787/api/features" "$1" && grep -qx "curl:http://127.0.0.1:8787/api/features/truth" "$1"' _ "$MOCK_EVENTS_LOG"
check "(q1) v2 deploy.finished recorded with v2 head and self-upgrade reason" \
  grep -Fqx "spawn:v2:mission deployed --head $Q_HEAD_V2 --ok true --by owner --reason self-upgrade v2" "$MOCK_EVENTS_LOG"
check "(q1) contract truth curl precedes the v2 deploy record" \
  bash -c 'awk "/^curl:http:\/\/127.0.0.1:8787\/api\/features\/truth$/{t=NR} /^spawn:v2:mission deployed/{d=NR} END{exit !(t && d && t < d)}" "$1"' _ "$MOCK_EVENTS_LOG"
check "(q1) successful contract upgrade performed no rollback stop" \
  bash -c '! grep -q "^systemctl:stop:" "$1"' _ "$MOCK_EVENTS_LOG"
check "(q1) bearer token never appears in curl argv (stdin -K transport)" \
  bash -c '! grep -q "'"$Q_TOKEN_CANARY"'" "$1"' _ "$MOCK_CURL_ARGV_LOG"
check "(q1) token and DSN leak nowhere in output/state/audit/events/argv" \
  bash -c '! grep -qE "'"$Q_TOKEN_CANARY"'|CANARY_Q_DSN_PW_7f3a" "$1" "$2" "$3/upgrade-state.json" "$3/upgrade-audit.jsonl" "$4" "$5"' \
    _ "$scratch/q1.out" "$scratch/q1.err" "$rsi_q1" "$MOCK_EVENTS_LOG" "$MOCK_CURL_ARGV_LOG"

# (q1b) Contract PASS when server_build_head is present and main_landings is omitted
# (Wave 3B removal readiness) with empty missions [].
rsi_q1b="$scratch/rsi-q1b"
seed_initial_v1 "$rsi_q1b" "control-plane"
add_feature_landings "$rsi_q1b/releases/v1" "$Q_HEAD_V1"
make_release "$rsi_q1b" "v2" "control-plane" "dir"
add_feature_landings "$rsi_q1b/releases/v2" "$Q_HEAD_V2"
export MOCK_RSI_DIR="$rsi_q1b"
rm -f "$MOCK_SYSCTL_STATE"/*
: >"$MOCK_EVENTS_LOG"
echo "server_head_only" >"$MOCK_SYSCTL_STATE/feature_bad_mode"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=8010 \
SPAWN_DATABASE_URL="$Q_DSN_CANARY" \
  bash "$upgrade_sh" --rsi-dir "$rsi_q1b" --role control-plane --version v2 \
  --verify-feature-contract --serve-token-file "$scratch/q-spawn.env" \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/q1b.out" 2>"$scratch/q1b.err" || rc=$?
check "(q1b) server_build_head without main_landings passes exit 0 (got $rc)" [ "$rc" -eq 0 ]
check "(q1b) verified diagnostic names server_build_head" grep -q "feature contract verified: /api/features server_build_head" "$scratch/q1b.out"
rm -f "$MOCK_SYSCTL_STATE/feature_bad_mode"

# q_negative <name> <new-tag> <bad-mode> <assert-reason-grep>: a contract
# failure on the NEW tag must fail the probe, auto-roll back to v1 (whose
# contract is good via tag-scoped mock), record the V1 head with a rollback
# reason, and NEVER record the failed new tag.
q_negative() {
  local name=$1 newtag=$2 badmode=$3 reason_pat=$4
  local rsi="$scratch/rsi-$name"
  seed_initial_v1 "$rsi" "control-plane"
  add_feature_landings "$rsi/releases/v1" "$Q_HEAD_V1"
  make_release "$rsi" "$newtag" "control-plane" "dir"
  add_feature_landings "$rsi/releases/$newtag" "$Q_HEAD_BAD"
  export MOCK_RSI_DIR="$rsi"
  rm -f "$MOCK_SYSCTL_STATE"/*
  : >"$MOCK_EVENTS_LOG"
  : >"$MOCK_CURL_ARGV_LOG"
  echo "$newtag" >"$MOCK_SYSCTL_STATE/feature_bad_on_unitver"
  echo "$badmode" >"$MOCK_SYSCTL_STATE/feature_bad_mode"
  local qrc=0
  SPAWN_UPGRADE_NOW_EPOCH=8100 \
  SPAWN_DATABASE_URL="$Q_DSN_CANARY" \
    bash "$upgrade_sh" --rsi-dir "$rsi" --role control-plane --version "$newtag" \
    --verify-feature-contract --serve-token-file "$scratch/q-spawn.env" \
    --probe-retries 1 --probe-interval 0 \
    --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
    >"$scratch/$name.out" 2>"$scratch/$name.err" || qrc=$?
  check "($name) contract $badmode triggers automatic rollback exit 3 (got $qrc)" [ "$qrc" -eq 3 ]
  check "($name) current restored to releases/v1" [ "$(readlink "$rsi/current")" = "releases/v1" ]
  check "($name) state rolled_back from $newtag to v1" \
    jq_ok '.status == "rolled_back" and .current_version == "v1" and .rolled_back_from == "'"$newtag"'"' "$rsi/upgrade-state.json"
  check "($name) failure reason '$reason_pat' reaches state and stderr" \
    bash -c 'jq -e --arg p "$1" ".reason | contains(\$p)" "$2/upgrade-state.json" >/dev/null && grep -q "$1" "$3"' _ "$reason_pat" "$rsi" "$scratch/$name.err"
  check "($name) rollback records prev_tag v1 head with rollback reason" \
    grep -Fqx "spawn:v1:mission deployed --head $Q_HEAD_V1 --ok true --by owner --reason rollback $newtag -> v1" "$MOCK_EVENTS_LOG"
  check "($name) failed new tag $newtag NEVER recorded deploy.finished" \
    bash -c '! grep -q "spawn:'"$newtag"':mission deployed" "$1"' _ "$MOCK_EVENTS_LOG"
  check "($name) bad contract curl for $newtag precedes the v1 rollback record" \
    bash -c 'awk -v t="'"$newtag"'" "/api\/features/{f=NR} /spawn:v1:mission deployed/{d=NR} END{exit !(f && d && f < d)}" "$1"' _ "$MOCK_EVENTS_LOG"
  check "($name) token/DSN do not leak" \
    bash -c '! grep -qE "'"$Q_TOKEN_CANARY"'|CANARY_Q_DSN_PW_7f3a" "$1" "$2" "$3/upgrade-state.json" "$3/upgrade-audit.jsonl" "$4" "$5"' \
      _ "$scratch/$name.out" "$scratch/$name.err" "$rsi" "$MOCK_EVENTS_LOG" "$MOCK_CURL_ARGV_LOG"
  rm -f "$MOCK_SYSCTL_STATE/feature_bad_on_unitver" "$MOCK_SYSCTL_STATE/feature_bad_mode"
}
q_negative q2-purity "v3-dirty" "purity_dirty" "purity.clean is not true"
q_negative q3-head "v3-headbad" "truth_head_mismatch" "snapshot_head"
q_negative q4-503 "v3-truth503" "truth_503" "returned HTTP 503"
q_negative q4b-srvhead "v3-srvheadbad" "server_head_mismatch" "server_build_head="
q_negative q4c-mainhead "v3-mainheadbad" "main_head_mismatch" "main_landings.head="
q_negative q4d-counts "v3-badcounts" "bad_single_truth_counts" "single_truth_counts is missing or invalid"

# (q5) The contract gate is enabled by an inline SPAWN_SERVE_TOKEN alone (no
# flag, no token file): a good contract still passes with 0 rollback and the
# inline token stays out of argv/artifacts.
rsi_q5="$scratch/rsi-q5"
seed_initial_v1 "$rsi_q5" "control-plane"
add_feature_landings "$rsi_q5/releases/v1" "$Q_HEAD_V1"
make_release "$rsi_q5" "v2" "control-plane" "dir"
add_feature_landings "$rsi_q5/releases/v2" "$Q_HEAD_V2"
export MOCK_RSI_DIR="$rsi_q5"
rm -f "$MOCK_SYSCTL_STATE"/*
: >"$MOCK_EVENTS_LOG"
: >"$MOCK_CURL_ARGV_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=8200 \
SPAWN_SERVE_TOKEN="$Q_INLINE_TOKEN" \
  bash "$upgrade_sh" --rsi-dir "$rsi_q5" --role control-plane --version v2 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/q5.out" 2>"$scratch/q5.err" || rc=$?
check "(q5) inline SPAWN_SERVE_TOKEN alone enables contract PASS exit 0 (got $rc)" [ "$rc" -eq 0 ]
check "(q5) contract verified with token-env enablement" grep -q "feature contract verified" "$scratch/q5.out"
check "(q5) inline token absent from curl argv and all artifacts" \
  bash -c '! grep -q "'"$Q_INLINE_TOKEN"'" "$1" "$2" "$3/upgrade-state.json" "$3/upgrade-audit.jsonl" "$4" "$5"' \
    _ "$scratch/q5.out" "$scratch/q5.err" "$rsi_q5" "$MOCK_EVENTS_LOG" "$MOCK_CURL_ARGV_LOG"

# (q6) Explicit manual --rollback records the RESTORED prev_tag's head with a
# `rollback <from> -> <prev>` reason (the symmetric recording requirement).
rsi_q6="$scratch/rsi-q6"
seed_initial_v1 "$rsi_q6" "control-plane"
add_feature_landings "$rsi_q6/releases/v1" "$Q_HEAD_V1"
make_release "$rsi_q6" "v2" "control-plane" "dir"
add_feature_landings "$rsi_q6/releases/v2" "$Q_HEAD_V2"
export MOCK_RSI_DIR="$rsi_q6"
rm -f "$MOCK_SYSCTL_STATE"/*
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=8300 \
SPAWN_DATABASE_URL="$Q_DSN_CANARY" \
  bash "$upgrade_sh" --rsi-dir "$rsi_q6" --role control-plane --version v2 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/q6-up.out" 2>&1 || rc=$?
check "(q6) baseline v1->v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(q6) forward upgrade recorded v2 head" \
  grep -Fq "spawn:v2:mission deployed --head $Q_HEAD_V2" "$MOCK_EVENTS_LOG"
: >"$MOCK_EVENTS_LOG"
: >"$MOCK_CURL_ARGV_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=8320 \
SPAWN_DATABASE_URL="$Q_DSN_CANARY" \
  bash "$upgrade_sh" --rsi-dir "$rsi_q6" --role control-plane --rollback \
  --reason "q6 symmetric rollback drill" \
  --verify-feature-contract --serve-token-file "$scratch/q-spawn.env" \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/q6-rb.out" 2>"$scratch/q6-rb.err" || rc=$?
check "(q6) manual rollback with contract PASS exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(q6) current restored to releases/v1, status rolled_back" \
  bash -c '[ "$(readlink "$1/current")" = "releases/v1" ] && jq -e ".status==\"rolled_back\" and .current_version==\"v1\" and .rolled_back_from==\"v2\"" "$1/upgrade-state.json" >/dev/null' _ "$rsi_q6"
check "(q6) manual rollback records prev_tag v1 head with rollback reason" \
  grep -Fqx "spawn:v1:mission deployed --head $Q_HEAD_V1 --ok true --by owner --reason rollback v2 -> v1" "$MOCK_EVENTS_LOG"
check "(q6) rollback contract fetched both endpoints against v1" \
  bash -c 'grep -qx "curl:http://127.0.0.1:8787/api/features" "$1" && grep -qx "curl:http://127.0.0.1:8787/api/features/truth" "$1"' _ "$MOCK_EVENTS_LOG"

# -----------------------------------------------------------------------------
# Scenario (r): upgrade-watchdog.sh --truth-url / --serve-token-file tick
# verification of /api/features/truth (HTTP 200), env overrides, and a
# truth-503 threshold rollback whose post-rollback truth probe is healthy.
# -----------------------------------------------------------------------------
R_TOKEN_CANARY='CANARY_R_WD_TOKEN_abc123'
printf '%s\n' "$R_TOKEN_CANARY" >"$scratch/r-wd.token"
chmod 0600 "$scratch/r-wd.token"
rsi_r="$scratch/rsi-r"
seed_initial_v1 "$rsi_r" "control-plane"
add_feature_landings "$rsi_r/releases/v1" "$Q_HEAD_V1"
make_release "$rsi_r" "v2" "control-plane" "dir"
add_feature_landings "$rsi_r/releases/v2" "$Q_HEAD_V2"
export MOCK_RSI_DIR="$rsi_r"
rm -f "$MOCK_SYSCTL_STATE"/*
rc=0
SPAWN_UPGRADE_NOW_EPOCH=9000 \
  bash "$upgrade_sh" --rsi-dir "$rsi_r" --role control-plane --version v2 \
  --watch-window-secs 600 --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/r0.out" 2>&1 || rc=$?
check "(r0) watchdog-truth baseline v1->v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]

# (r1) Healthy tick with explicit flags + raw token file.
: >"$MOCK_EVENTS_LOG"
: >"$MOCK_CURL_ARGV_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=9100 \
  bash "$watchdog_sh" --rsi-dir "$rsi_r" --failure-threshold 3 \
  --truth-url "http://127.0.0.1:8787/api/features/truth" \
  --serve-token-file "$scratch/r-wd.token" \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/r1.out" 2>"$scratch/r1.err" || rc=$?
check "(r1) watchdog truth HTTP 200 tick exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(r1) state stays active with zero failures at v2" \
  jq_ok '.status == "active" and .consecutive_failures == 0 and .current_version == "v2"' "$rsi_r/upgrade-state.json"
check "(r1) truth endpoint probed over HTTP" grep -qx "curl:http://127.0.0.1:8787/api/features/truth" "$MOCK_EVENTS_LOG"
check "(r1) watchdog token never in curl argv" \
  bash -c '! grep -q "'"$R_TOKEN_CANARY"'" "$1"' _ "$MOCK_CURL_ARGV_LOG"
check "(r1) watchdog token leaks nowhere in output/state/audit/events" \
  bash -c '! grep -q "'"$R_TOKEN_CANARY"'" "$1" "$2" "$3/upgrade-state.json" "$3/upgrade-audit.jsonl" "$4"' \
    _ "$scratch/r1.out" "$scratch/r1.err" "$rsi_r" "$MOCK_EVENTS_LOG"

# (r1b) The same via SPAWN_WATCHDOG_TRUTH_URL + SPAWN_WATCHDOG_SERVE_TOKEN_FILE.
: >"$MOCK_EVENTS_LOG"
: >"$MOCK_CURL_ARGV_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=9150 \
SPAWN_WATCHDOG_TRUTH_URL="http://127.0.0.1:8787/api/features/truth" \
SPAWN_WATCHDOG_SERVE_TOKEN_FILE="$scratch/r-wd.token" \
  bash "$watchdog_sh" --rsi-dir "$rsi_r" --failure-threshold 3 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/r1b.out" 2>"$scratch/r1b.err" || rc=$?
check "(r1b) watchdog truth env overrides tick exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(r1b) truth endpoint probed via env URL" grep -qx "curl:http://127.0.0.1:8787/api/features/truth" "$MOCK_EVENTS_LOG"
check "(r1b) env-file token never in argv or output" \
  bash -c '! grep -q "'"$R_TOKEN_CANARY"'" "$1" "$2" "$3"' _ "$MOCK_CURL_ARGV_LOG" "$scratch/r1b.out" "$scratch/r1b.err"

# (r2) Truth 503 for the v2 unit at threshold 1 -> watchdog rolls back to v1;
# the tag-scoped mock answers truth 200 once the serve is back on v1, so the
# rollback verification succeeds and the watchdog exits 0.
echo "v2" >"$MOCK_SYSCTL_STATE/feature_bad_on_unitver"
echo "truth_503" >"$MOCK_SYSCTL_STATE/feature_bad_mode"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=9200 \
  bash "$watchdog_sh" --rsi-dir "$rsi_r" --failure-threshold 1 \
  --truth-url "http://127.0.0.1:8787/api/features/truth" \
  --serve-token-file "$scratch/r-wd.token" \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/r2.out" 2>"$scratch/r2.err" || rc=$?
check "(r2) truth 503 threshold rollback watchdog exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(r2) watchdog rolled current back to releases/v1" [ "$(readlink "$rsi_r/current")" = "releases/v1" ]
check "(r2) state rolled_back v2 -> v1" \
  jq_ok '.status == "rolled_back" and .current_version == "v1" and .rolled_back_from == "v2"' "$rsi_r/upgrade-state.json"
check "(r2) audit records watchdog rolled_back" \
  bash -c 'grep -q "\"actor\":\"watchdog\",\"event\":\"rolled_back\"" "$1/upgrade-audit.jsonl"' _ "$rsi_r"
check "(r2) truth probe saw the 503 on v2 and the healthy 200 after rollback" \
  bash -c 'grep -c "curl:http://127.0.0.1:8787/api/features/truth" "$1" | grep -q "^[2-9]$"' _ "$MOCK_EVENTS_LOG"
rm -f "$MOCK_SYSCTL_STATE/feature_bad_on_unitver" "$MOCK_SYSCTL_STATE/feature_bad_mode"

# -----------------------------------------------------------------------------
# Scenario (s): Co-located control-plane + worker role (--role unified)
# -----------------------------------------------------------------------------
rsi_s="$scratch/rsi-s"
seed_initial_v1 "$rsi_s" "control-plane"
add_feature_landings "$rsi_s/releases/v1" "$Q_HEAD_V1"
make_release "$rsi_s" "v2" "control-plane" "dir"
add_feature_landings "$rsi_s/releases/v2" "$Q_HEAD_V2"
export MOCK_RSI_DIR="$rsi_s"
rm -f "$MOCK_SYSCTL_STATE"/*
# Intentionally keep spawn-node.service cleanly stopped while the 4 unified
# core/worker units are active (gateway, serve, loop, integrate).
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/activestate.spawn-node.service"
echo "dead" >"$MOCK_SYSCTL_STATE/substate.spawn-node.service"
echo "success" >"$MOCK_SYSCTL_STATE/result.spawn-node.service"
: >"$MOCK_EVENTS_LOG"

# (s1) Happy path: backup -> drain (simulating NRestarts=1 on integrate) ->
# clean stop of spawn-integrate (resetting NRestarts=0) -> symlink flip ->
# init-db -> ordered restart (gateway -> serve -> loop -> integrate) ->
# HTTP probes + worker settle -> deploy.finished recorded.
rc=0
SPAWN_UPGRADE_NOW_EPOCH=10000 \
SPAWN_DATABASE_URL="$Q_DSN_CANARY" \
SPAWN_UPGRADE_DRAIN_CMD="printf 'hook:drain\n' >>'$MOCK_EVENTS_LOG'; echo 1 >'$MOCK_SYSCTL_STATE/nrestarts.spawn-integrate.service'" \
SPAWN_UPGRADE_PRE_BACKUP_CMD="printf 'hook:backup\n' >>'$MOCK_EVENTS_LOG'" \
  bash "$upgrade_sh" --rsi-dir "$rsi_s" --role unified --version v2 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/s1.out" 2>"$scratch/s1.err" || rc=$?
check "(s1) unified v1->v2 upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(s1) state active, role=unified, current=v2, excludes inactive spawn-node.service" \
  jq_ok '.status == "active" and .role == "unified" and .current_version == "v2" and .previous_version == "v1" and .units == ["spawn-node-gateway.service","spawn-serve.service","spawn-loop.service","spawn-integrate.service"]' "$rsi_s/upgrade-state.json"
check "(s1) cleanly stopped spawn-node.service stayed inactive and un-restarted" \
  bash -c '[ "$(cat "$1/activestate.spawn-node.service")" = "inactive" ] && ! grep -q "spawn-node.service" "$2"' _ "$MOCK_SYSCTL_STATE" "$MOCK_EVENTS_LOG"
check "(s1) rollback-stopped-units cleaned up and integrate NRestarts=0" \
  bash -c '[ ! -e "$1/rollback-stopped-units" ] && [ "$(cat "$2/nrestarts.spawn-integrate.service")" = "0" ]' _ "$rsi_s" "$MOCK_SYSCTL_STATE"
check "(s1) strict lifecycle order backup < drain < stop(integrate) < init-db < gw < serve < loop < integrate" \
  bash -c 'awk "
    /^hook:backup$/ {b=NR}
    /^hook:drain$/ {d=NR}
    /^systemctl:stop:spawn-integrate\.service$/ {st=NR}
    /^spawn:v2:init-db$/ {db=NR}
    /^systemctl:restart:spawn-node-gateway\.service$/ {gw=NR}
    /^systemctl:restart:spawn-serve\.service$/ {sv=NR}
    /^systemctl:restart:spawn-loop\.service$/ {lp=NR}
    /^systemctl:restart:spawn-integrate\.service$/ {ig=NR}
    END {exit !(b && d && st && db && gw && sv && lp && ig && b<d && d<st && st<db && db<gw && gw<sv && sv<lp && lp<ig)}
  " "$1"' _ "$MOCK_EVENTS_LOG"
check "(s1) HTTP probes ran for serve & gateway and v2 deploy.finished recorded" \
  bash -c 'grep -qx "curl:http://127.0.0.1:8787/" "$1" && grep -qx "curl:http://127.0.0.1:18096/" "$1" && grep -Fq "spawn:v2:mission deployed --head $Q_HEAD_V2" "$1"' _ "$MOCK_EVENTS_LOG"

# (s2) Post-drain failure (v3 init-db fails): stop(integrate) already ran
# cleanly before symlink switch, yet automatic rollback brings
# spawn-integrate.service back on releases/v2 (active/running, NRestarts=0).
make_release "$rsi_s" "v3" "control-plane" "dir" "1"
add_feature_landings "$rsi_s/releases/v3" "$Q_HEAD_BAD"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=10100 \
SPAWN_DATABASE_URL="$Q_DSN_CANARY" \
SPAWN_UPGRADE_DRAIN_CMD="printf 'hook:drain\n' >>'$MOCK_EVENTS_LOG'" \
  bash "$upgrade_sh" --rsi-dir "$rsi_s" --role unified --version v3 \
  --skip-backup --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/s2.out" 2>"$scratch/s2.err" || rc=$?
check "(s2) post-drain init-db failure triggers auto-rollback exit 3 (got $rc)" [ "$rc" -eq 3 ]
check "(s2) current rolled back to releases/v2 with rolled_back status" \
  bash -c '[ "$(readlink "$1/current")" = "releases/v2" ] && jq -e ".status==\"rolled_back\" and .role==\"unified\" and .current_version==\"v2\" and .rolled_back_from==\"v3\"" "$1/upgrade-state.json" >/dev/null' _ "$rsi_s"
check "(s2) post-drain stop occurred AND rollback restarted spawn-integrate back to releases/v2 with NRestarts=0" \
  bash -c 'grep -qx "systemctl:stop:spawn-integrate.service" "$1" && grep -qx "systemctl:restart:spawn-integrate.service" "$1" && [ "$(cat "$2/activestate.spawn-integrate.service")" = "active" ] && [ "$(cat "$2/substate.spawn-integrate.service")" = "running" ] && [ "$(cat "$2/unitver.spawn-integrate.service")" = "releases/v2" ] && [ "$(cat "$2/nrestarts.spawn-integrate.service")" = "0" ] && [ ! -e "$3/rollback-stopped-units" ]' _ "$MOCK_EVENTS_LOG" "$MOCK_SYSCTL_STATE" "$rsi_s"

# (s3) Unified fail-closed pre-switch refusals
make_release "$rsi_s" "v4-missing-gw" "worker-node" "dir"
: >"$MOCK_EVENTS_LOG"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_s" --role unified --version v4-missing-gw \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/s3a.out" 2>&1 || rc=$?
check "(s3a) unified refuses release missing spawn-node-gateway pre-switch (exit $rc)" \
  bash -c '[ "$1" -eq 1 ] && [ "$(readlink "$2/current")" = "releases/v2" ] && [ ! -s "$3" ]' _ "$rc" "$rsi_s" "$MOCK_EVENTS_LOG"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_s" --role unified --version v2 --db-blind \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/s3b.out" 2>&1 || rc=$?
check "(s3b) unified --db-blind without --skip-init-db refused (exit $rc)" [ "$rc" -eq 1 ]

# (s4) Upgrade watchdog supports role=unified: healthy tick + 503 rollback
rsi_s_wd="$scratch/rsi-s-wd"
seed_initial_v1 "$rsi_s_wd" "control-plane"
add_feature_landings "$rsi_s_wd/releases/v1" "$Q_HEAD_V1"
make_release "$rsi_s_wd" "v2" "control-plane" "dir"
add_feature_landings "$rsi_s_wd/releases/v2" "$Q_HEAD_V2"
export MOCK_RSI_DIR="$rsi_s_wd"
rm -f "$MOCK_SYSCTL_STATE"/*
echo "inactive" >"$MOCK_SYSCTL_STATE/active.spawn-node.service"
echo "inactive" >"$MOCK_SYSCTL_STATE/activestate.spawn-node.service"
echo "dead" >"$MOCK_SYSCTL_STATE/substate.spawn-node.service"
echo "success" >"$MOCK_SYSCTL_STATE/result.spawn-node.service"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=10200 \
  bash "$upgrade_sh" --rsi-dir "$rsi_s_wd" --role unified --version v2 \
  --skip-drain --watch-window-secs 600 --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/s4-init.out" 2>&1 || rc=$?
check "(s4-init) unified watchdog baseline v1->v2 exits 0 (got $rc)" [ "$rc" -eq 0 ]

: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=10300 \
  bash "$watchdog_sh" --rsi-dir "$rsi_s_wd" --failure-threshold 2 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/s4a.out" 2>&1 || rc=$?
check "(s4a) watchdog healthy unified tick exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(s4a) state remains active role=unified consecutive_failures=0" \
  jq_ok '.status == "active" and .role == "unified" and .consecutive_failures == 0 and .current_version == "v2"' "$rsi_s_wd/upgrade-state.json"

echo "v2" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
: >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=10350 \
  bash "$watchdog_sh" --rsi-dir "$rsi_s_wd" --failure-threshold 1 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/s4b.out" 2>&1 || rc=$?
check "(s4b) watchdog 503 threshold rollback on unified exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(s4b) watchdog rolled current back to releases/v1 for role=unified" \
  bash -c '[ "$(readlink "$1/current")" = "releases/v1" ] && jq -e ".status==\"rolled_back\" and .role==\"unified\" and .current_version==\"v1\" and .rolled_back_from==\"v2\"" "$1/upgrade-state.json" >/dev/null' _ "$rsi_s_wd"
check "(s4b) all 4 active unified units restarted back onto releases/v1 and spawn-node stayed inactive" \
  bash -c '[ "$(cat "$1/unitver.spawn-node-gateway.service")" = "releases/v1" ] && [ "$(cat "$1/unitver.spawn-serve.service")" = "releases/v1" ] && [ "$(cat "$1/unitver.spawn-loop.service")" = "releases/v1" ] && [ "$(cat "$1/unitver.spawn-integrate.service")" = "releases/v1" ] && [ "$(cat "$1/activestate.spawn-node.service")" = "inactive" ]' _ "$MOCK_SYSCTL_STATE"
rm -f "$MOCK_SYSCTL_STATE/serve_code_by_unitver"

# (t) #623 activation gate: one update_id across Pending -> TrialPrepared ->
# Committed | RolledBack, kept by the watchdog's rollback of the update it
# watches.
rsi_t="$scratch/rsi-t"
seed_initial_v1 "$rsi_t" "control-plane"
make_release "$rsi_t" "v2" "control-plane" "dir"
make_release "$rsi_t" "v3-bad" "control-plane" "dir"
export MOCK_RSI_DIR="$rsi_t"
rm -f "${MOCK_SYSCTL_STATE:?}"/*
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_t" --role control-plane --version v2 --update-id upd-t1 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/t1.out" 2>&1 || rc=$?
check "(t1) committed upgrade records update_id upd-t1 as active (rc $rc)" \
  bash -c '[ "$1" -eq 0 ] && jq -e ".status==\"active\" and .update_id==\"upd-t1\" and .current_version==\"v2\"" "$2/upgrade-state.json" >/dev/null' _ "$rc" "$rsi_t"
check "(t1) audit walks upgrading -> trial_prepared -> active under upd-t1" \
  bash -c '[ "$(jq -r "select(.update_id==\"upd-t1\") | .event" "$1/upgrade-audit.jsonl" | paste -sd,)" = "upgrading,trial_prepared,active" ]' _ "$rsi_t"
check "(t1) impact summary printed before the switch" \
  grep -q "impact: update_id=upd-t1 role=control-plane v1 -> v2 restarts 2 unit(s)" "$scratch/t1.out"
echo "v3-bad" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_t" --role control-plane --version v3-bad --update-id upd-t2 \
  --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/t2.out" 2>&1 || rc=$?
check "(t2) failed trial rolls back (exit 3, got $rc) recording RolledBack{upd-t2, reason}" \
  bash -c '[ "$1" -eq 3 ] && jq -e ".status==\"rolled_back\" and .update_id==\"upd-t2\" and .rolled_back_from==\"v3-bad\" and .current_version==\"v2\" and (.reason|length>0)" "$2/upgrade-state.json" >/dev/null' _ "$rc" "$rsi_t"
check "(t2) audit walks upgrading -> trial_prepared -> rolled_back under upd-t2" \
  bash -c '[ "$(jq -r "select(.update_id==\"upd-t2\") | .event" "$1/upgrade-audit.jsonl" | paste -sd,)" = "upgrading,trial_prepared,rolled_back" ]' _ "$rsi_t"
rm -f "$MOCK_SYSCTL_STATE/serve_code_by_unitver"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_t" --role control-plane --version v3-bad --update-id upd-t3 \
  --probe-retries 1 --probe-interval 0 --watch-window-secs 600 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/t3.out" 2>&1 || rc=$?
check "(t3) v2 -> v3-bad commits as upd-t3 (rc $rc)" jq_ok '.status == "active" and .update_id == "upd-t3"' "$rsi_t/upgrade-state.json"
echo "v3-bad" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
rc=0
bash "$watchdog_sh" --rsi-dir "$rsi_t" --failure-threshold 1 --probe-retries 1 --probe-interval 0 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/t3w.out" 2>&1 || rc=$?
check "(t3) watchdog rollback keeps the watched update_id upd-t3 (rc $rc)" \
  jq_ok '.status == "rolled_back" and .update_id == "upd-t3" and .rolled_back_from == "v3-bad"' "$rsi_t/upgrade-state.json"
rm -f "$MOCK_SYSCTL_STATE/serve_code_by_unitver"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_t" --role control-plane --version v2 --update-id 'bad id' \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >/dev/null 2>&1 || rc=$?
check "(t4) malformed --update-id is a usage error (exit 2, got $rc)" [ "$rc" -eq 2 ]

# (t5) Self-hosted run: from inside spawn-serve.service's cgroup the run hands
# itself to a transient unit, which finishes the upgrade even though the
# invoker dies (the mock systemd-run detaches it, then exits as if SIGKILLed).
cat >"$mock_bin/systemd-run" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >"${MOCK_SYSTEMD_RUN_ARGV:?}"
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
shift
( "$@" >"$MOCK_SYSTEMD_RUN_ARGV.out" 2>&1; echo "$?" >"$MOCK_SYSTEMD_RUN_ARGV.rc" ) </dev/null &
exit 137
EOF
chmod 755 "$mock_bin/systemd-run"
rsi_t5="$scratch/rsi-t5"
seed_initial_v1 "$rsi_t5" "control-plane"
make_release "$rsi_t5" "v2" "control-plane" "dir"
export MOCK_RSI_DIR="$rsi_t5" MOCK_SYSTEMD_RUN_ARGV="$scratch/t5.argv"
rm -f "${MOCK_SYSCTL_STATE:?}"/*
echo "/user.slice/app.slice/spawn-serve.service" >"$MOCK_SYSCTL_STATE/controlgroup.spawn-serve.service"
rc=0
bash -c 'source "$1"; shift; self_cgroup_path() { echo /user.slice/app.slice/spawn-serve.service/agent; }; main "$@"' _ \
  "$upgrade_sh" --rsi-dir "$rsi_t5" --role control-plane --version v2 --update-id upd-t5 \
  --probe-retries 1 --probe-interval 0 --systemd-run "$mock_bin/systemd-run --user" \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/t5.out" 2>&1 || rc=$?
for _ in $(seq 1 100); do
  [ -s "$scratch/t5.argv.rc" ] && break
  sleep 0.1
done
check "(t5) self-hosted run hands off to transient unit spawn-self-upgrade-upd-t5 (--collect --wait, log path)" \
  bash -c '[ "$1" -eq 137 ] && grep -q -- "--collect --wait --quiet --unit spawn-self-upgrade-upd-t5" "$2" && grep -q "StandardOutput=append:$3/upgrade-logs/upd-t5.log" "$2" && grep -q -- "--setenv=HOME" "$2" && grep -q "handing off to transient unit spawn-self-upgrade-upd-t5" "$4"' _ "$rc" "$scratch/t5.argv" "$rsi_t5" "$scratch/t5.out"
check "(t5) transient run completed the upgrade after its invoker died" \
  bash -c '[ "$(cat "$1.rc")" = 0 ] && [ "$(readlink "$2/current")" = "releases/v2" ] && jq -e ".status==\"active\" and .update_id==\"upd-t5\"" "$2/upgrade-state.json" >/dev/null' _ "$scratch/t5.argv" "$rsi_t5"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_t5" --role control-plane --rollback --update-id upd-t6 \
  --probe-retries 1 --probe-interval 0 --systemd-run /bin/false \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/t6.out" 2>&1 || rc=$?
check "(t6) a run outside every restarted unit's cgroup never hands off (rc $rc)" \
  bash -c '[ "$1" -eq 0 ] && ! grep -q "handing off" "$2"' _ "$rc" "$scratch/t6.out"

# (u) #606 body_min_rate guard (#623): every artifact download on the
# upgrade chain streams to disk with curl -o and fails below 32 KiB/s for
# 60s instead of hanging.
for f in "$repo/scripts/fleet-sync-node.sh" "$repo/scripts/fleet-rollout.sh"; do
  check "(u) $(basename "$f"): every curl download carries --speed-limit 32768 --speed-time 60" \
    bash -c 'n=$(grep -cE "^\s*curl -fsSL.*--max-time [0-9]+" "$1"); [ "$n" -gt 0 ] && [ "$(grep -cE "^\s*curl -fsSL.*--speed-limit 32768 --speed-time 60" "$1")" -eq "$n" ]' _ "$f"
done

# (v1) Post-upgrade automatic release pruning retains current/previous/top-3 + recent pre-upgrade-*
rsi_v1="$scratch/rsi-v1"
seed_initial_v1 "$rsi_v1" "worker-node"
export MOCK_RSI_DIR="$rsi_v1"
rm -f "$MOCK_SYSCTL_STATE"/*
for tag in v2 v3 v4 v5; do
  make_release "$rsi_v1" "$tag" "worker-node" "dir"
  mkdir -p "$rsi_v1/web-extracted/$tag"
done
mkdir -p "$rsi_v1/web-extracted/v1"
make_release "$rsi_v1" "pre-upgrade-20261201T000000Z" "worker-node" "dir"
make_release "$rsi_v1" "pre-upgrade-20261101T000000Z" "worker-node" "dir"
# Stamp deterministic mtimes relative to SPAWN_UPGRADE_NOW_EPOCH=2000000000 (2033-05-18 UTC)
touch -d "@1999990000" "$rsi_v1/releases/v1"
touch -d "@1999991000" "$rsi_v1/releases/v2"
touch -d "@1999992000" "$rsi_v1/releases/v3"
touch -d "@1999993000" "$rsi_v1/releases/v4"
touch -d "@1999994000" "$rsi_v1/releases/v5"
touch -d "@1999500000" "$rsi_v1/releases/pre-upgrade-20261201T000000Z" # ~5.8d old -> kept
touch -d "@1998000000" "$rsi_v1/releases/pre-upgrade-20261101T000000Z" # ~23d old -> pruned
ln -sfn "releases/v4" "$rsi_v1/current"
ln -sfn "releases/v3" "$rsi_v1/previous"

rc=0
SPAWN_UPGRADE_NOW_EPOCH=2000000000 \
  bash "$upgrade_sh" --rsi-dir "$rsi_v1" --role worker-node --db-blind --version v5 \
  --skip-drain --worker-settle-secs 0 --probe-retries 1 --probe-interval 0 \
  --units spawn-node.service --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" \
  >"$scratch/v1.out" 2>&1 || rc=$?
check "(v1) worker-node v4->v5 upgrade with release pruning exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(v1) current=v5, previous=v4, v3 (top-3), and recent pre-upgrade-* kept; v1, v2, web-extracted/{v1,v2}, old pre-upgrade-* pruned" \
  bash -c '
    [ -d "$1/releases/v5" ] && [ -d "$1/releases/v4" ] && [ -d "$1/releases/v3" ] &&
    [ -d "$1/releases/pre-upgrade-20261201T000000Z" ] &&
    [ ! -e "$1/releases/v1" ] && [ ! -e "$1/releases/v2" ] &&
    [ ! -e "$1/web-extracted/v1" ] && [ ! -e "$1/web-extracted/v2" ] &&
    [ ! -e "$1/releases/pre-upgrade-20261101T000000Z" ]
  ' _ "$rsi_v1"

# -----------------------------------------------------------------------------
# Scenario (w): A worker/unified upgrade syncs the missions' controller tree
# to the missions' main, keeping the live generation's node_modules and gate
# slot; a failing sync is a warning, never the upgrade's failure.
# -----------------------------------------------------------------------------
rsi_w="$scratch/rsi-w"
seed_initial_v1 "$rsi_w" "worker-node"
make_release "$rsi_w" "v2" "worker-node" "none"
export MOCK_RSI_DIR="$rsi_w"
rm -f "$MOCK_SYSCTL_STATE"/*
: >"$MOCK_EVENTS_LOG"

# The missions' bare source: main is `new`, and the controller tree sits on
# its parent `old`, which the source holds too.
git init -q --bare "$rsi_w/missions/spawn.git"
ctrl_src="$scratch/controller-src"
mkdir -p "$ctrl_src"
git -C "$ctrl_src" init -q
git -C "$ctrl_src" -c user.name=t -c user.email=t@t commit -q --allow-empty -m one
old_commit=$(git -C "$ctrl_src" rev-parse HEAD)
git -C "$ctrl_src" -c user.name=t -c user.email=t@t commit -q --allow-empty -m two
new_commit=$(git -C "$ctrl_src" rev-parse HEAD)
git -C "$ctrl_src" push -q "$rsi_w/missions/spawn.git" HEAD:main

controller="$rsi_w/controllers/spawn"
mkdir -p "$controller/deploy" "$controller/web/node_modules" "$controller/bin"
printf '%s\n' "$old_commit" >"$controller/.controller"
printf '#!/usr/bin/env bash\nprintf "controller:%%s\\n" "$*" >>"%s"\n' "$MOCK_EVENTS_LOG" \
  >"$controller/deploy/controller.sh"
chmod +x "$controller/deploy/controller.sh"
printf '#!/usr/bin/env bash\nexit 0\n' >"$controller/bin/spawn-gate"
chmod +x "$controller/bin/spawn-gate"

rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_w" --role worker-node --version v2 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/w1.out" 2>&1 || rc=$?
check "(w1) worker-node upgrade exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(w1) the controller tree is rebuilt on missions main with the live node_modules and gate slot" \
  grep -qx "controller:update spawn $rsi_w/missions/spawn.git $new_commit $controller/web/node_modules $controller/bin/spawn-gate" "$MOCK_EVENTS_LOG"
check "(w1) the sync is reported" grep -q "controller sync: controllers/spawn ${old_commit:0:12} -> ${new_commit:0:12}" "$scratch/w1.out"

# A sync that fails is a warning: the upgrade stays successful.
printf '%s\n' "$old_commit" >"$controller/.controller"
printf '#!/usr/bin/env bash\nexit 1\n' >"$controller/deploy/controller.sh"
make_release "$rsi_w" "v3" "worker-node" "none"
: >"$MOCK_EVENTS_LOG"
rc=0
bash "$upgrade_sh" --rsi-dir "$rsi_w" --role worker-node --version v3 \
  --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 \
  --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/w2.out" 2>&1 || rc=$?
check "(w2) a failed controller sync never fails the upgrade (got $rc)" [ "$rc" -eq 0 ]
check "(w2) the failure is a warning naming the commit left behind" \
  grep -q "controller sync: controller.sh update spawn failed; controllers/spawn stays on ${old_commit:0:12}" "$scratch/w2.out"

echo "test-self-upgrade: $passed passed, $failures failed"
[ "$failures" -eq 0 ]
