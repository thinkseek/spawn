#!/usr/bin/env bash
# Offline contract suite for deploy/self-upgrade.sh and deploy/upgrade-watchdog.sh:
#   (a) Fail-closed SHA256SUMS/layout/permission/unlisted-exec checks & --dry-run
#   (b) Control-plane upgrade (web.tar.gz perm norm, pre-backup, init-db,
#       gateway->serve order), manual --rollback & secret redaction
#   (c) Canary probe failure (HTTP 503, NRestarts>0) auto-rollback (exit 3)
#   (d) Worker-node Epoch Drain, post-drain stop order, detached spawn-hc survival
#   (e) External upgrade-watchdog.sh threshold, recovery reset, window expiry,
#       rollback without calling bin/spawn, owner clean-stop vs crash distinction
#   (f-m) --db-blind refusal/pass, evil tar symlink refusal, legacy first-upgrade
#         pre-upgrade-* snapshot, 0 active units refusal, flock FD leak guard
#   (s-w) Unified role + watchdog, #623 update_id lifecycle & self-hosted
#         transient-unit handoff, #606 body_min_rate, release pruning, controller sync
set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
upgrade_sh=$repo/deploy/self-upgrade.sh
watchdog_sh=$repo/deploy/upgrade-watchdog.sh
# shellcheck source=deploy/test-common.sh
. "$repo/deploy/test-common.sh"

unset SPAWN_UPGRADE_VERIFY_FEATURE_CONTRACT SPAWN_SERVE_TOKEN_FILE SPAWN_SERVE_TOKEN \
  SPAWN_WATCHDOG_TRUTH_URL SPAWN_WATCHDOG_SERVE_TOKEN_FILE

real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/spawn-self-upgrade-test.XXXXXX")
hc_pid=""
cleanup() {
  [ -n "${hc_pid-}" ] && kill -0 "$hc_pid" 2>/dev/null && { kill "$hc_pid" 2>/dev/null || true; wait "$hc_pid" 2>/dev/null || true; }
  chmod -R u+rwX "$scratch" 2>/dev/null || true
  rm_tree "$scratch"
}
trap cleanup EXIT

fake_home=$scratch/home; mkdir -p "$fake_home/.local/bin"
export HOME="$fake_home"
guard_scratch_home "$scratch" "$real_home" HOME

mock_bin=$scratch/mocks; mkdir -p "$mock_bin"
export MOCK_SYSCTL_STATE="$scratch/sysctl-state" MOCK_EVENTS_LOG="$scratch/events.log"
mkdir -p "$MOCK_SYSCTL_STATE"

# Mock systemctl supporting unit active/substate/result/nrestarts/controlgroup & Wants=
cat >"$mock_bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
sd=${MOCK_SYSCTL_STATE:?}; log=${MOCK_EVENTS_LOG:?}; job_mode=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --user) shift ;;
    --job-mode=*) job_mode=${1#--job-mode=}; shift ;;
    --job-mode) job_mode=${2-}; shift 2 ;;
    *) break ;;
  esac
done
cmd=${1-}; shift || true
norm() { case $1 in *.service|*.socket|*.path|*.timer|*.target) printf '%s\n' "$1" ;; *) printf '%s.service\n' "$1" ;; esac; }
load_state() { [ -f "$sd/loadstate.$1" ] && cat "$sd/loadstate.$1" || { [[ "$1" == *.socket || "$1" == *.path ]] && echo not-found || echo loaded; }; }
is_act() {
  case $(load_state "$1") in not-found|masked) return 1 ;; esac
  [ -f "$sd/activestate.$1" ] && [ "$(cat "$sd/activestate.$1")" != active ] && return 1
  [ -f "$sd/active.$1" ] && [ "$(cat "$sd/active.$1")" != active ] && return 1
  return 0
}
activate() {
  local act=$1 u=$2 cur=""
  [ ! -f "$sd/fail_restart.$u" ] || return 1
  [ -n "${MOCK_RSI_DIR-}" ] && [ -L "$MOCK_RSI_DIR/current" ] && readlink -- "$MOCK_RSI_DIR/current" >"$sd/unitver.$u"
  printf 'active\n' >"$sd/active.$u"; printf 'active\n' >"$sd/activestate.$u"
  printf 'running\n' >"$sd/substate.$u"; printf 'success\n' >"$sd/result.$u"
  [ -f "$sd/unitver.$u" ] && cur=$(basename "$(cat "$sd/unitver.$u")")
  if [ "$act" = restart ] && [ -f "$sd/bump_nrestarts_on.$u" ] && [ "$cur" = "$(cat "$sd/bump_nrestarts_on.$u")" ]; then
    echo 2 >"$sd/nrestarts.$u"
  else echo 0 >"$sd/nrestarts.$u"; fi
}
case "$cmd" in
  show)
    prop="" u=""
    while [ "$#" -gt 0 ]; do case "$1" in -p) prop=$2; shift 2 ;; --value) shift ;; *) u=$(norm "$1"); shift ;; esac; done
    case "$prop" in
      ActiveState) [ -f "$sd/activestate.$u" ] && cat "$sd/activestate.$u" || { is_act "$u" && echo active || echo inactive; } ;;
      SubState) [ -f "$sd/substate.$u" ] && cat "$sd/substate.$u" || { is_act "$u" && echo running || echo dead; } ;;
      Result) [ -f "$sd/result.$u" ] && cat "$sd/result.$u" || echo success ;;
      NRestarts) [ -f "$sd/nrestarts.$u" ] && cat "$sd/nrestarts.$u" || echo 0 ;;
      LoadState) load_state "$u" ;;
      ExecStartPre) [ -f "$sd/execstartpre.$u" ] && cat "$sd/execstartpre.$u" || echo "" ;;
      ControlGroup) [ -f "$sd/controlgroup.$u" ] && cat "$sd/controlgroup.$u" || echo "" ;;
      *) echo "" ;;
    esac ;;
  is-active) [ "${1-}" = --quiet ] && shift || true; is_act "$(norm "${1-}")" ;;
  stop)
    us=(); for a in "$@"; do us+=("$(norm "$a")"); done
    printf 'systemctl:stop:%s\n' "${us[*]}" >>"$log"
    for u in "${us[@]}"; do
      printf 'inactive\n' >"$sd/active.$u"; printf 'inactive\n' >"$sd/activestate.$u"
      printf 'dead\n' >"$sd/substate.$u"; printf 'success\n' >"$sd/result.$u"; echo 0 >"$sd/nrestarts.$u"
    done ;;
  restart|start)
    u=""; while [ "$#" -gt 0 ]; do case "$1" in --job-mode=*) job_mode=${1#--job-mode=}; shift ;; --job-mode) job_mode=$2; shift 2 ;; *) u=$(norm "$1"); shift ;; esac; done
    printf 'systemctl:%s:%s\n' "$cmd" "$u" >>"$log"
    activate "$cmd" "$u" || exit 1
    if [ "$u" = spawn-integrate.service ] && [ "$job_mode" != ignore-requirements ] && [ "$(load_state spawn-loop.service)" != not-found ] && ! is_act spawn-loop.service; then
      printf 'systemctl:wants-start:spawn-loop.service\n' >>"$log"; activate start spawn-loop.service || true
    fi ;;
  *) printf 'systemctl:%s:%s\n' "$cmd" "$*" >>"$log" ;;
esac
EOF
chmod 755 "$mock_bin/systemctl"

# Mock curl responding to :18096 (gateway) and :8787 (serve)
cat >"$mock_bin/curl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
sd=${MOCK_SYSCTL_STATE:?}; log=${MOCK_EVENTS_LOG:?}; url=""
for a in "$@"; do url=$a; done
printf 'curl:%s\n' "$url" >>"$log"
code=200
case "$url" in
  *":18096"*) [ -f "$sd/gateway_code" ] && code=$(cat "$sd/gateway_code") || code=404 ;;
  *":8787"*)
    if [ -f "$sd/serve_code_by_unitver" ] && [ -f "$sd/unitver.spawn-serve.service" ] &&
       [ "$(basename "$(cat "$sd/unitver.spawn-serve.service")")" = "$(cat "$sd/serve_code_by_unitver")" ]; then code=503
    elif [ -f "$sd/serve_code" ]; then code=$(cat "$sd/serve_code")
    else code=200; fi ;;
esac
printf '%s' "$code"
[ "$code" != "000" ] || exit 7
EOF
chmod 755 "$mock_bin/curl"

rehash_release() { (cd "$1" && find . -maxdepth 4 -type f ! -name 'SHA256SUMS' | sed 's#^\./##' | LC_ALL=C sort | xargs sha256sum >SHA256SUMS); }
make_release() {
  local rsi=$1 tag=$2 role=$3 web_mode=${4:-dir} fail_init=${5:-0}
  local rdir="$rsi/releases/$tag"; mkdir -p "$rdir"
  cat >"$rdir/spawn" <<EOF
#!/usr/bin/env bash
set -euo pipefail
echo "spawn:$tag:\$*" >>"\${MOCK_EVENTS_LOG:?}"
[ "\${SPAWN_STUB_FORBID_CALL:-0}" = 1 ] && { echo FORBIDDEN_BIN_SPAWN_CALL >>"\$MOCK_EVENTS_LOG"; exit 99; }
[ "\${1-}" = init-db ] && [ "$fail_init" = 1 ] && { echo "init-db fail $tag" >&2; exit 1; }
[ "\${1-}" = integrate ] && [ "\${2-}" = --drain ] && echo "drain_saw_current=\$(readlink -- "$rsi/current" || true)" >>"\$MOCK_EVENTS_LOG"
exit 0
EOF
  chmod 755 "$rdir/spawn"
  mk_exec "$rdir/spawn-hc" "#!/usr/bin/env bash
echo hc:$tag"
  if [ "$role" = control-plane ] || [ "$role" = both ]; then
    mk_exec "$rdir/spawn-node-gateway" "#!/usr/bin/env bash
echo gw:$tag"
    if [ "$web_mode" = dir ]; then
      mkdir -p "$rdir/web/dist/assets"
      printf '<html>%s</html>\n' "$tag" >"$rdir/web/dist/index.html"
      printf 'console.log("%s");\n' "$tag" >"$rdir/web/dist/assets/app.js"
    elif [ "$web_mode" = tar-restrictive ]; then
      local pd="$scratch/pack-$tag"; rm_tree "$pd"; mkdir -p "$pd/dist/locked"
      printf '<html>%s</html>\n' "$tag" >"$pd/dist/index.html"
      printf 'body{}\n' >"$pd/dist/locked/style.css"
      chmod 0600 "$pd/dist/locked/style.css"; chmod 0500 "$pd/dist/locked"
      tar -czf "$rdir/web.tar.gz" -C "$pd" dist
      chmod 0755 "$pd/dist/locked"; rm_tree "$pd"
    fi
  fi
  if [ "$role" = worker-node ] || [ "$role" = both ]; then
    mk_exec "$rdir/spawn-node" "#!/usr/bin/env bash
echo node:$tag"
  fi
  rehash_release "$rdir"
}
seed_v1() {
  local rsi=$1 role=$2; mkdir -p "$rsi/releases" "$rsi/bin"
  make_release "$rsi" v1 "$role" dir
  ln -s releases/v1 "$rsi/current"; ln -s releases/v1 "$rsi/previous"
  for b in spawn spawn-node-gateway spawn-hc spawn-node; do
    [ -x "$rsi/releases/v1/$b" ] && ln -s "../current/$b" "$rsi/bin/$b" || true
  done
  [ -d "$rsi/releases/v1/web/dist" ] && ln -s current/web/dist "$rsi/web" || true
}
run_upg() {
  local rsi=$1; shift
  bash "$upgrade_sh" --rsi-dir "$rsi" --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" "$@"
}
run_wd() {
  local rsi=$1; shift
  bash "$watchdog_sh" --rsi-dir "$rsi" --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" "$@"
}

# --- (a) Fail-closed SHA256SUMS, layout, permissions, unlisted exec, --dry-run ---
rsi_a="$scratch/rsi-a"; seed_v1 "$rsi_a" control-plane; export MOCK_RSI_DIR="$rsi_a"
for bad_case in tamper-bin tamper-web missing-gw-sum traversal noexec unlisted-bin evil-tar; do
  tag="v2-$bad_case"; make_release "$rsi_a" "$tag" control-plane dir
  case "$bad_case" in
    tamper-bin) mk_exec "$rsi_a/releases/$tag/spawn" '#!/bin/sh
echo EVIL' ;;
    tamper-web) printf '<html>PWNED</html>\n' >"$rsi_a/releases/$tag/web/dist/index.html" ;;
    missing-gw-sum) grep -v 'spawn-node-gateway' "$rsi_a/releases/$tag/SHA256SUMS" >"$scratch/s" && mv "$scratch/s" "$rsi_a/releases/$tag/SHA256SUMS" ;;
    traversal) printf '%064d  ../escape\n' 0 >>"$rsi_a/releases/$tag/SHA256SUMS" ;;
    noexec) chmod 0644 "$rsi_a/releases/$tag/spawn"; rehash_release "$rsi_a/releases/$tag" ;;
    unlisted-bin) mk_exec "$rsi_a/releases/$tag/extra-tool" '#!/bin/sh
echo EXTRA' ;;
    evil-tar)
      rm_tree "$rsi_a/releases/$tag/web"
      local_ep="$scratch/evil-pack"; rm_tree "$local_ep"; mkdir -p "$local_ep/dist"
      ln -s /etc/passwd "$local_ep/dist/leak"
      tar -czf "$rsi_a/releases/$tag/web.tar.gz" -C "$local_ep" dist
      rehash_release "$rsi_a/releases/$tag" ;;
  esac
  : >"$MOCK_EVENTS_LOG"; rc=0
  run_upg "$rsi_a" --role control-plane --version "$tag" >"$scratch/a.out" 2>&1 || rc=$?
  assert_eq "(a) $bad_case rejected (rc=1)" "$rc" "1"
  assert_eq "(a) $bad_case kept v1" "$(readlink "$rsi_a/current")" "releases/v1"
  check "(a) $bad_case touched no systemctl" [ ! -s "$MOCK_EVENTS_LOG" ]
done

make_release "$rsi_a" v2-dry control-plane dir; rc=0
run_upg "$rsi_a" --role control-plane --version v2-dry --dry-run >"$scratch/dry.out" 2>&1 || rc=$?
assert_eq "(a) --dry-run rc=0" "$rc" "0"
assert_eq "(a) --dry-run kept v1" "$(readlink "$rsi_a/current")" "releases/v1"

# --- (b) Control-plane happy path, tar perms, pre-backup, manual rollback & redaction ---
rsi_b="$scratch/rsi-b"; seed_v1 "$rsi_b" control-plane; make_release "$rsi_b" v2 control-plane tar-restrictive
export MOCK_RSI_DIR="$rsi_b"; rm -f "$MOCK_SYSCTL_STATE"/*; : >"$MOCK_EVENTS_LOG"
rc=0
SPAWN_UPGRADE_NOW_EPOCH=1000 \
SPAWN_UPGRADE_PRE_BACKUP_CMD="printf 'backup:current=%s\n' \"\$(readlink '$rsi_b/current')\" >>'$MOCK_EVENTS_LOG'" \
  run_upg "$rsi_b" --role control-plane --version v2 --probe-retries 2 --probe-interval 0 >"$scratch/b1.out" 2>&1 || rc=$?
assert_eq "(b) control-plane v1->v2 rc=0" "$rc" "0"
assert_eq "(b) current=v2" "$(readlink "$rsi_b/current")" "releases/v2"
assert_eq "(b) web->web-extracted/v2" "$(readlink "$rsi_b/web")" "web-extracted/v2"
assert_eq "(b) extracted dir mode 755" "$(stat -c %a "$rsi_b/web-extracted/v2/locked")" "755"
assert_eq "(b) extracted file mode 644" "$(stat -c %a "$rsi_b/web-extracted/v2/locked/style.css")" "644"
assert_grep "(b) pre-backup saw v1" "backup:current=releases/v1" "$MOCK_EVENTS_LOG"
assert_grep "(b) init-db ran on v2" "spawn:v2:init-db" "$MOCK_EVENTS_LOG"
check "(b) gateway restarted before serve" bash -c 'awk "/^systemctl:restart:spawn-node-gateway\.service$/{g=NR} /^systemctl:restart:spawn-serve\.service$/{s=NR} END{exit !(g && s && g < s)}" "$1"' _ "$MOCK_EVENTS_LOG"
check "(b) state JSON active" jq_ok '.status=="active" and .current_version=="v2" and .previous_version=="v1" and .watch_window_until==1600' "$rsi_b/upgrade-state.json"

rc=0
run_upg "$rsi_b" --role control-plane --rollback --reason "postgres://u:TOPSECRET_XYZ@db:5432/s drill" \
  --probe-retries 2 --probe-interval 0 >"$scratch/b2.out" 2>&1 || rc=$?
assert_eq "(b) manual rollback rc=0" "$rc" "0"
assert_eq "(b) rollback current=v1" "$(readlink "$rsi_b/current")" "releases/v1"
assert_not_grep "(b) secret redacted in state" "TOPSECRET_XYZ" "$rsi_b/upgrade-state.json"
assert_not_grep "(b) secret redacted in out" "TOPSECRET_XYZ" "$scratch/b2.out"

# --- (c) Canary probe failures (HTTP 503 & NRestarts>0) auto-rollback (exit 3) ---
rm -f "$MOCK_SYSCTL_STATE"/*
run_upg "$rsi_b" --role control-plane --version v2 --probe-retries 1 --probe-interval 0 >/dev/null
for fail_kind in http503 nrestarts; do
  tag="v3-$fail_kind"; make_release "$rsi_b" "$tag" control-plane dir
  rm -f "$MOCK_SYSCTL_STATE/serve_code_by_unitver" "$MOCK_SYSCTL_STATE/bump_nrestarts_on.spawn-serve.service"
  [ "$fail_kind" = http503 ] && echo "$tag" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver" \
                             || echo "$tag" >"$MOCK_SYSCTL_STATE/bump_nrestarts_on.spawn-serve.service"
  rc=0; run_upg "$rsi_b" --role control-plane --version "$tag" --probe-retries 2 --probe-interval 0 >"$scratch/c.out" 2>&1 || rc=$?
  assert_eq "(c) $fail_kind auto-rollback exit 3" "$rc" "3"
  assert_eq "(c) $fail_kind restored v2" "$(readlink "$rsi_b/current")" "releases/v2"
  check "(c) $fail_kind state rolled_back" jq_ok ".status==\"rolled_back\" and .rolled_back_from==\"$tag\"" "$rsi_b/upgrade-state.json"
done

# --- (d) Worker-node Epoch Drain, post-drain stop order, spawn-hc survival ---
rsi_d="$scratch/rsi-d"; seed_v1 "$rsi_d" worker-node
make_release "$rsi_d" v2 worker-node none; make_release "$rsi_d" v3-fail worker-node none
export MOCK_RSI_DIR="$rsi_d"; rm -f "$MOCK_SYSCTL_STATE"/*; : >"$MOCK_EVENTS_LOG"
setsid sleep 300 </dev/null >/dev/null 2>&1 & hc_pid=$!
rc=0
run_upg "$rsi_d" --role worker-node --version v2 --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 >"$scratch/d1.out" 2>&1 || rc=$?
assert_eq "(d) worker v1->v2 rc=0" "$rc" "0"
assert_grep "(d) drain saw v1" "drain_saw_current=releases/v1" "$MOCK_EVENTS_LOG"
check "(d) order drain < stop(integrate) < loop < integrate < node" bash -c 'awk "
  /^spawn:v1:integrate --drain$/{d=NR} /^systemctl:stop:spawn-integrate\.service$/{st=NR}
  /^systemctl:restart:spawn-loop\.service$/{l=NR} /^systemctl:restart:spawn-integrate\.service$/{i=NR}
  /^systemctl:restart:spawn-node\.service$/{n=NR} END{exit !(d && st && l && i && n && d<st && st<l && l<i && i<n)}" "$1"' _ "$MOCK_EVENTS_LOG"
check "(d) spawn-hc survived upgrade" kill -0 "$hc_pid"

echo "v3-fail" >"$MOCK_SYSCTL_STATE/bump_nrestarts_on.spawn-loop.service"
rc=0; run_upg "$rsi_d" --role worker-node --version v3-fail --probe-retries 1 --probe-interval 0 --worker-settle-secs 1 >"$scratch/d2.out" 2>&1 || rc=$?
assert_eq "(d2) worker rollback exit 3" "$rc" "3"
assert_eq "(d2) worker restored v2" "$(readlink "$rsi_d/current")" "releases/v2"
check "(d2) spawn-hc survived rollback" kill -0 "$hc_pid"
kill "$hc_pid" 2>/dev/null || true; wait "$hc_pid" 2>/dev/null || true; hc_pid=""

# --- (e/n) Watchdog threshold, no-bin-spawn rollback, recovery reset, window expiry, clean-stop ---
rsi_e="$scratch/rsi-e"; seed_v1 "$rsi_e" control-plane; make_release "$rsi_e" v2 control-plane dir
export MOCK_RSI_DIR="$rsi_e"; rm -f "$MOCK_SYSCTL_STATE"/*
SPAWN_UPGRADE_NOW_EPOCH=2000 run_upg "$rsi_e" --role control-plane --version v2 --watch-window-secs 600 --probe-retries 1 --probe-interval 0 >/dev/null
echo "v2" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
SPAWN_UPGRADE_NOW_EPOCH=2010 run_wd "$rsi_e" --failure-threshold 2 --probe-retries 1 --probe-interval 0 >/dev/null 2>&1
check "(e) 1st failure increments consecutive_failures=1" jq_ok '.status=="active" and .consecutive_failures==1' "$rsi_e/upgrade-state.json"
rm -f "$MOCK_SYSCTL_STATE/serve_code_by_unitver"
SPAWN_UPGRADE_NOW_EPOCH=2020 run_wd "$rsi_e" --failure-threshold 2 --probe-retries 1 --probe-interval 0 >/dev/null 2>&1
check "(e) recovery resets consecutive_failures=0" jq_ok '.status=="active" and .consecutive_failures==0' "$rsi_e/upgrade-state.json"
echo "v2" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"; : >"$MOCK_EVENTS_LOG"
SPAWN_STUB_FORBID_CALL=1 SPAWN_UPGRADE_NOW_EPOCH=2030 run_wd "$rsi_e" --failure-threshold 1 --probe-retries 1 --probe-interval 0 >/dev/null 2>&1
assert_eq "(e) watchdog rolled back to v1" "$(readlink "$rsi_e/current")" "releases/v1"
assert_not_grep "(e) watchdog never called bin/spawn" "FORBIDDEN_BIN_SPAWN_CALL" "$MOCK_EVENTS_LOG"
rm -f "$MOCK_SYSCTL_STATE/serve_code_by_unitver"

# Window expiry -> watchdog exits 0 without rolling back even on 503
SPAWN_UPGRADE_NOW_EPOCH=3000 run_upg "$rsi_e" --role control-plane --version v2 --watch-window-secs 60 --probe-retries 1 --probe-interval 0 >/dev/null
echo "v2" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
SPAWN_UPGRADE_NOW_EPOCH=3100 run_wd "$rsi_e" --failure-threshold 1 --probe-retries 1 --probe-interval 0 >/dev/null 2>&1
assert_eq "(e) expired window skips rollback & stays on v2" "$(readlink "$rsi_e/current")" "releases/v2"
rm -f "$MOCK_SYSCTL_STATE/serve_code_by_unitver"

# Clean stop (ActiveState=inactive, SubState=dead, Result=success) must NOT trigger watchdog rollback
rsi_n="$scratch/rsi-n"; seed_v1 "$rsi_n" worker-node; make_release "$rsi_n" v2 worker-node none
export MOCK_RSI_DIR="$rsi_n"; rm -f "$MOCK_SYSCTL_STATE"/*
SPAWN_UPGRADE_NOW_EPOCH=4000 run_upg "$rsi_n" --role worker-node --version v2 --skip-drain --worker-settle-secs 0 --probe-retries 1 --probe-interval 0 >/dev/null
echo inactive >"$MOCK_SYSCTL_STATE/active.spawn-loop.service"
echo inactive >"$MOCK_SYSCTL_STATE/activestate.spawn-loop.service"
echo dead >"$MOCK_SYSCTL_STATE/substate.spawn-loop.service"
echo success >"$MOCK_SYSCTL_STATE/result.spawn-loop.service"
for ep in 4010 4020 4030; do SPAWN_UPGRADE_NOW_EPOCH=$ep run_wd "$rsi_n" --failure-threshold 2 --probe-retries 1 --probe-interval 0 >/dev/null 2>&1; done
assert_eq "(n) owner clean-stop never triggers rollback" "$(readlink "$rsi_n/current")" "releases/v2"

# --- (f/h/k) --db-blind contract, legacy snapshot pre-upgrade-*, 0 active units refusal ---
rsi_f="$scratch/rsi-f"; seed_v1 "$rsi_f" worker-node; make_release "$rsi_f" v2 worker-node none
export MOCK_RSI_DIR="$rsi_f"; rm -f "$MOCK_SYSCTL_STATE"/*
echo "%h/.local/share/spawn-rsi/bin/spawn init-db" >"$MOCK_SYSCTL_STATE/execstartpre.spawn-loop.service"
rc=0; run_upg "$rsi_f" --role worker-node --db-blind --version v2 --skip-drain --units spawn-loop.service >"$scratch/f1.out" 2>&1 || rc=$?
assert_eq "(f) --db-blind refused on spawn-loop (rc=1)" "$rc" "1"
rc=0; run_upg "$rsi_f" --role worker-node --db-blind --version v2 --skip-drain --worker-settle-secs 0 --units spawn-node.service --probe-retries 1 --probe-interval 0 >"$scratch/f2.out" 2>&1 || rc=$?
assert_eq "(f) --db-blind accepted on spawn-node (rc=0)" "$rc" "0"

# Legacy non-symlink first-upgrade snapshot -> pre-upgrade-*
rsi_h="$scratch/rsi-h"; mkdir -p "$rsi_h/bin" "$rsi_h/web" "$rsi_h/releases"
mk_exec "$rsi_h/bin/spawn" '#!/bin/sh
echo legacy'
mk_exec "$rsi_h/bin/spawn-node-gateway" '#!/bin/sh
echo legacy-gw'
printf '<html>legacy</html>\n' >"$rsi_h/web/index.html"
make_release "$rsi_h" v2 control-plane dir
export MOCK_RSI_DIR="$rsi_h"; rm -f "$MOCK_SYSCTL_STATE"/*
rc=0; run_upg "$rsi_h" --role control-plane --version v2 --probe-retries 1 --probe-interval 0 >"$scratch/h.out" 2>&1 || rc=$?
assert_eq "(h) legacy first upgrade rc=0" "$rc" "0"
check "(h) previous points to pre-upgrade-* snapshot" bash -c '[[ "$(readlink "$1/previous")" == releases/pre-upgrade-* ]]' _ "$rsi_h"

# 0 active units -> fail closed
rsi_k="$scratch/rsi-k"; seed_v1 "$rsi_k" control-plane; make_release "$rsi_k" v2 control-plane dir
export MOCK_RSI_DIR="$rsi_k"; rm -f "$MOCK_SYSCTL_STATE"/*
echo inactive >"$MOCK_SYSCTL_STATE/activestate.spawn-serve.service"
echo inactive >"$MOCK_SYSCTL_STATE/activestate.spawn-node-gateway.service"
rc=0; run_upg "$rsi_k" --role control-plane --version v2 >"$scratch/k.out" 2>&1 || rc=$?
assert_eq "(k) 0 active units fails closed (rc=1)" "$rc" "1"

# --- (s/t/u/v/w) Unified + watchdog, #623 update_id & handoff, #606 speed-limit, prune, controller sync ---
rsi_s="$scratch/rsi-s"; seed_v1 "$rsi_s" both; make_release "$rsi_s" v2 both dir
export MOCK_RSI_DIR="$rsi_s"; rm -f "$MOCK_SYSCTL_STATE"/*
echo inactive >"$MOCK_SYSCTL_STATE/activestate.spawn-node.service"
SPAWN_UPGRADE_NOW_EPOCH=5000 run_upg "$rsi_s" --role unified --version v2 --skip-drain --watch-window-secs 600 --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 >/dev/null
echo "v2" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
SPAWN_UPGRADE_NOW_EPOCH=5050 run_wd "$rsi_s" --failure-threshold 1 --probe-retries 1 --probe-interval 0 >/dev/null 2>&1
assert_eq "(s) unified watchdog rolled back to v1" "$(readlink "$rsi_s/current")" "releases/v1"
rm -f "$MOCK_SYSCTL_STATE/serve_code_by_unitver"

# #623 update_id lifecycle & self-hosted transient-unit handoff
rsi_t="$scratch/rsi-t"; seed_v1 "$rsi_t" control-plane; make_release "$rsi_t" v2 control-plane dir; make_release "$rsi_t" v3-bad control-plane dir
export MOCK_RSI_DIR="$rsi_t"; rm -f "$MOCK_SYSCTL_STATE"/*
run_upg "$rsi_t" --role control-plane --version v2 --update-id upd-t1 --probe-retries 1 --probe-interval 0 >"$scratch/t1.out" 2>&1
assert_eq "(t1) audit walks upgrading,trial_prepared,active" "$(jq -r 'select(.update_id=="upd-t1")|.event' "$rsi_t/upgrade-audit.jsonl" | paste -sd,)" "upgrading,trial_prepared,active"
echo "v3-bad" >"$MOCK_SYSCTL_STATE/serve_code_by_unitver"
rc=0; run_upg "$rsi_t" --role control-plane --version v3-bad --update-id upd-t2 --probe-retries 1 --probe-interval 0 >"$scratch/t2.out" 2>&1 || rc=$?
assert_eq "(t2) failed trial exit 3" "$rc" "3"
assert_eq "(t2) audit walks upgrading,trial_prepared,rolled_back" "$(jq -r 'select(.update_id=="upd-t2")|.event' "$rsi_t/upgrade-audit.jsonl" | paste -sd,)" "upgrading,trial_prepared,rolled_back"
rm -f "$MOCK_SYSCTL_STATE/serve_code_by_unitver"
rc=0; run_upg "$rsi_t" --role control-plane --version v2 --update-id 'bad id' >/dev/null 2>&1 || rc=$?
assert_eq "(t4) malformed update_id exit 2" "$rc" "2"

cat >"$mock_bin/systemd-run" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >"${MOCK_SYSTEMD_RUN_ARGV:?}"
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done; shift
( "$@" >"$MOCK_SYSTEMD_RUN_ARGV.out" 2>&1; echo "$?" >"$MOCK_SYSTEMD_RUN_ARGV.rc" ) </dev/null &
exit 137
EOF
chmod 755 "$mock_bin/systemd-run"
rsi_t5="$scratch/rsi-t5"; seed_v1 "$rsi_t5" control-plane; make_release "$rsi_t5" v2 control-plane dir
export MOCK_RSI_DIR="$rsi_t5" MOCK_SYSTEMD_RUN_ARGV="$scratch/t5.argv"
rm -f "$MOCK_SYSCTL_STATE"/*; echo "/user.slice/app.slice/spawn-serve.service" >"$MOCK_SYSCTL_STATE/controlgroup.spawn-serve.service"
rc=0
bash -c 'source "$1"; shift; self_cgroup_path() { echo /user.slice/app.slice/spawn-serve.service/agent; }; main "$@"' _ \
  "$upgrade_sh" --rsi-dir "$rsi_t5" --role control-plane --version v2 --update-id upd-t5 --probe-retries 1 --probe-interval 0 \
  --systemd-run "$mock_bin/systemd-run --user" --systemctl "$mock_bin/systemctl --user" --curl "$mock_bin/curl" >"$scratch/t5.out" 2>&1 || rc=$?
for _ in $(seq 1 100); do [ -s "$scratch/t5.argv.rc" ] && break; sleep 0.1; done
assert_eq "(t5) self-hosted handoff exit 137" "$rc" "137"
assert_eq "(t5) transient unit finished upgrade" "$(cat "$scratch/t5.argv.rc"):$(readlink "$rsi_t5/current")" "0:releases/v2"

# #606 body_min_rate guard
for f in "$repo/scripts/fleet-sync-node.sh" "$repo/scripts/fleet-rollout.sh"; do
  check "(u) $(basename "$f") curl carries --speed-limit 32768 --speed-time 60" bash -c '
    n=$(grep -cE "^\s*curl -fsSL.*--max-time [0-9]+" "$1")
    [ "$n" -gt 0 ] && [ "$(grep -cE "^\s*curl -fsSL.*--speed-limit 32768 --speed-time 60" "$1")" -eq "$n" ]' _ "$f"
done

# (v1) Post-upgrade release pruning
rsi_v1="$scratch/rsi-v1"; seed_v1 "$rsi_v1" worker-node; export MOCK_RSI_DIR="$rsi_v1"; rm -f "$MOCK_SYSCTL_STATE"/*
for tag in v2 v3 v4 v5; do make_release "$rsi_v1" "$tag" worker-node dir; mkdir -p "$rsi_v1/web-extracted/$tag"; done
mkdir -p "$rsi_v1/web-extracted/v1"
make_release "$rsi_v1" pre-upgrade-20261201T000000Z worker-node dir
make_release "$rsi_v1" pre-upgrade-20261101T000000Z worker-node dir
touch -d "@1999990000" "$rsi_v1/releases/v1"; touch -d "@1999991000" "$rsi_v1/releases/v2"
touch -d "@1999992000" "$rsi_v1/releases/v3"; touch -d "@1999993000" "$rsi_v1/releases/v4"
touch -d "@1999994000" "$rsi_v1/releases/v5"
touch -d "@1999500000" "$rsi_v1/releases/pre-upgrade-20261201T000000Z"
touch -d "@1998000000" "$rsi_v1/releases/pre-upgrade-20261101T000000Z"
ln -sfn releases/v4 "$rsi_v1/current"; ln -sfn releases/v3 "$rsi_v1/previous"
SPAWN_UPGRADE_NOW_EPOCH=2000000000 run_upg "$rsi_v1" --role worker-node --db-blind --version v5 --skip-drain \
  --worker-settle-secs 0 --probe-retries 1 --probe-interval 0 --units spawn-node.service >/dev/null
check "(v1) prunes v1,v2,old pre-upgrade-* & keeps v3,v4,v5,recent pre-upgrade-*" bash -c '
  [ -d "$1/releases/v5" ] && [ -d "$1/releases/v4" ] && [ -d "$1/releases/v3" ] &&
  [ -d "$1/releases/pre-upgrade-20261201T000000Z" ] && [ ! -e "$1/releases/v1" ] && [ ! -e "$1/releases/v2" ] &&
  [ ! -e "$1/web-extracted/v1" ] && [ ! -e "$1/releases/pre-upgrade-20261101T000000Z" ]' _ "$rsi_v1"

# (w) Missions controller sync (happy + non-fatal failure)
rsi_w="$scratch/rsi-w"; seed_v1 "$rsi_w" worker-node; make_release "$rsi_w" v2 worker-node none; make_release "$rsi_w" v3 worker-node none
export MOCK_RSI_DIR="$rsi_w"; rm -f "$MOCK_SYSCTL_STATE"/*; : >"$MOCK_EVENTS_LOG"
git init -q --bare "$rsi_w/missions/spawn.git"
csrc="$scratch/csrc"; git init -q "$csrc"
git -C "$csrc" -c user.name=t -c user.email=t@t commit -q --allow-empty -m one; old_c=$(git -C "$csrc" rev-parse HEAD)
git -C "$csrc" -c user.name=t -c user.email=t@t commit -q --allow-empty -m two; new_c=$(git -C "$csrc" rev-parse HEAD)
git -C "$csrc" push -q "$rsi_w/missions/spawn.git" HEAD:main
ctl_dir="$rsi_w/controllers/spawn"; mkdir -p "$ctl_dir/deploy" "$ctl_dir/web/node_modules" "$ctl_dir/bin"
printf '%s\n' "$old_c" >"$ctl_dir/.controller"
mk_exec "$ctl_dir/deploy/controller.sh" "#!/usr/bin/env bash
printf 'controller:%s\n' \"\$*\" >>\"$MOCK_EVENTS_LOG\""
mk_exec "$ctl_dir/bin/spawn-gate" '#!/usr/bin/env bash
exit 0'
run_upg "$rsi_w" --role worker-node --version v2 --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 >"$scratch/w1.out" 2>&1
assert_grep "(w1) controller synced to missions main" "controller:update spawn $rsi_w/missions/spawn.git $new_c $ctl_dir/web/node_modules $ctl_dir/bin/spawn-gate" "$MOCK_EVENTS_LOG"
printf '%s\n' "$old_c" >"$ctl_dir/.controller"; mk_exec "$ctl_dir/deploy/controller.sh" '#!/usr/bin/env bash
exit 1'
rc=0; run_upg "$rsi_w" --role worker-node --version v3 --probe-retries 1 --probe-interval 0 --worker-settle-secs 0 >"$scratch/w2.out" 2>&1 || rc=$?
assert_eq "(w2) failed controller sync stays non-fatal (rc=0)" "$rc" "0"
assert_grep "(w2) warns about sync failure" "controller sync: controller.sh update spawn failed" "$scratch/w2.out"

finish_suite "test-self-upgrade"
