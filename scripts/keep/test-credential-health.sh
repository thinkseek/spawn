#!/usr/bin/env bash
# Data-driven fault & audit tests for scripts/keep/credential-health.sh.
# Hermetic: fake /run/keep, fake systemctl/journalctl/curl, scratch alert file.
set -u

here=$(cd "$(dirname "$0")" && pwd)
check=$here/credential-health.sh
scratch=$(mktemp -d "${TMPDIR:-/tmp}/test-cred-health.XXXXXX") || exit 2
case $scratch in "$HOME"|"$HOME"/.config*|/run/keep*) echo "refusing scratch $scratch"; exit 2 ;; esac
uds_dir="" uds_pid=""
cleanup() {
  [ -n "${uds_pid-}" ] && { kill "$uds_pid" >/dev/null 2>&1 || true; wait "$uds_pid" 2>/dev/null || true; }
  python3 -I -c 'import shutil,sys; [shutil.rmtree(p, ignore_errors=True) for p in sys.argv[1:] if p]' "$uds_dir" "$scratch"
}
trap cleanup EXIT

fails=0; passed=0
pass() { printf 'ok   %s\n' "$1"; passed=$((passed + 1)); }
fail() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

bin=$scratch/bin; mkdir -p "$bin" "$scratch/keep" "$scratch/units" "$scratch/home"
cat >"$bin/systemctl" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  *is-active*) u=${!#}; [ -n "${FAKE_UNIT_STATES-}" ] && [ -f "$FAKE_UNIT_STATES/$u" ] && cat "$FAKE_UNIT_STATES/$u" || echo "$FAKE_ACTIVE" ;;
  *is-failed*) u=${!#}; [ -n "${FAKE_UNIT_FAILED-}" ] && [ -f "$FAKE_UNIT_FAILED/$u" ] && cat "$FAKE_UNIT_FAILED/$u" || echo "${FAKE_FAILED-}" ;;
  *" -p Type "*) echo "${FAKE_TYPE-}" ;;
  *ExecMainStartTimestamp*) echo "$FAKE_STARTED" ;;
  *InvocationID*) echo "${FAKE_INV-}" ;;
  *list-unit-files*) [ -n "${FAKE_UNITS-}" ] && ls "$FAKE_UNITS" ;;
  *" cat "*) u=${!#}; [ -n "${FAKE_UNITS-}" ] && [ -f "$FAKE_UNITS/$u" ] && cat "$FAKE_UNITS/$u" || cat "$FAKE_UNIT" ;;
esac
EOF
cat >"$bin/journalctl" <<'EOF'
#!/usr/bin/env bash
want=""; for a in "$@"; do case $a in _SYSTEMD_INVOCATION_ID=*) want=${a#*=} ;; esac; done
if [ -n "$want" ]; then awk -v w="$want" '/^@inv /{on=($2==w);next} on' "$FAKE_JOURNAL"
else grep -v '^@inv ' "$FAKE_JOURNAL"; fi
EOF
cat >"$bin/curl" <<'EOF'
#!/usr/bin/env bash
[ "${FAKE_REAL_CURL-}" = 1 ] && exec /usr/bin/curl "$@"
printf '%s' "$FAKE_HEALTH"
EOF
chmod +x "$bin"/*

printf 'typesafe.api-key | spawn-jev-relay.service | http://127.0.0.1:8790/healthz | jev-relay | ~/.config/spawn/typesafe.env | TYPESAFE_API_KEY | -\n' >"$scratch/one.manifest"

reset() {
  rm -f "$scratch/alerts" "$scratch/home/typesafe.env" "$scratch/units"/*
  printf 'made-up-test-value' >"$scratch/keep/typesafe.api-key"; chmod 600 "$scratch/keep/typesafe.api-key"
  touch -d '-10 min' "$scratch/keep/typesafe.api-key"
  mkdir -p "$scratch/credentials/spawn-jev-relay.service"
  cp -- "$scratch/keep/typesafe.api-key" "$scratch/credentials/spawn-jev-relay.service/typesafe.api-key"
  chmod 600 "$scratch/credentials/spawn-jev-relay.service/typesafe.api-key"
  printf '[Service]\nLoadCredential=typesafe.api-key:/run/keep/typesafe.api-key\nExecStart=/usr/bin/python3 relay\n' >"$scratch/unit"
  printf 'jev-relay: 200 600ms 5000B\n' >"$scratch/journal"
  export FAKE_ACTIVE=active FAKE_STARTED="$(date -d '-5 min' '+%a %F %T %z')" FAKE_HEALTH=200 CH_UPTIME_S=100000
  unset FAKE_INV FAKE_UNITS FAKE_UNIT_STATES FAKE_UNIT_FAILED FAKE_REAL_CURL
}
run() {
  PATH="$bin:$PATH" HOME="$scratch/home" FAKE_UNIT="$scratch/unit" FAKE_JOURNAL="$scratch/journal" \
    CH_KEEP_DIR="$scratch/keep" CH_LEGACY_FILE="$scratch/home/typesafe.env" CH_UNIT_DIR="$scratch/units" \
    CH_CREDENTIALS_ROOT="${CH_CREDENTIALS_ROOT:-$scratch/credentials}" \
    CH_MANIFEST="${CH_MANIFEST:-$scratch/one.manifest}" \
    CH_FAKE_ALERTS="$scratch/alerts" bash "$check" "$@"
}
fired() { grep -c "\"type\":\"alert.fired\".*credential_health:${2:-typesafe.api-key}:$1:" "$scratch/alerts" 2>/dev/null || true; }
cleared() { grep -c "\"type\":\"alert.cleared\".*credential_health:typesafe.api-key:$1:" "$scratch/alerts" 2>/dev/null || true; }
expect_only() {
  local n; n=$(grep -c '"type":"alert.fired"' "$scratch/alerts" 2>/dev/null || true)
  [ "$n" = 1 ] && [ "$(fired "$1")" = 1 ] && pass "$2" || { fail "$2 (alerts=$(cat "$scratch/alerts" 2>/dev/null))"; }
}
expect_ok() { [ ! -s "$scratch/alerts" ] && pass "$1" || fail "$1 (alerts=$(cat "$scratch/alerts" 2>/dev/null))"; }

# 1. Core fault-class matrix
reset; out=$(run); [ ! -s "$scratch/alerts" ] && grep -q '^credential-health: ok' <<<"$out" && pass "healthy: ok" || fail "healthy"
reset; rm "$scratch/keep/typesafe.api-key"; CH_UPTIME_S=300 run >/dev/null; expect_ok "missing delivery in boot grace"
reset; rm "$scratch/keep/typesafe.api-key"; CH_UPTIME_S=300 FAKE_ACTIVE=failed FAKE_HEALTH=000 run >/dev/null; expect_ok "reboot grace"
reset; rm "$scratch/keep/typesafe.api-key"; FAKE_ACTIVE=failed FAKE_HEALTH=000 run >/dev/null
[ "$(fired delivery_missing)" = 1 ] && [ "$(fired service_down)" = 1 ] && pass "post-grace missing + down fires both" || fail "post-grace both"
reset; rm "$scratch/keep/typesafe.api-key"; run >/dev/null; expect_only delivery_missing "missing delivery post-grace"
reset; chmod 644 "$scratch/keep/typesafe.api-key"; run >/dev/null; expect_only delivery_missing "bad mode 644"
reset; : >"$scratch/keep/typesafe.api-key"; run >/dev/null; expect_only delivery_missing "empty delivery"

# Issue #347: SHA-256 digest comparison vs mtime fallback
reset; touch "$scratch/keep/typesafe.api-key"; FAKE_STARTED="$(date -d '-10 min' '+%a %F %T %z')" run >/dev/null
expect_ok "same-bytes rewrite newer mtime stays healthy"
reset; printf 'rotated-secret-9981\n' >"$scratch/keep/typesafe.api-key"; chmod 600 "$scratch/keep/typesafe.api-key"
out=$(run); expect_only not_loaded "rotated delivery triggers not_loaded"
grep -q "loaded credential digest" <<<"$out" && ! grep -q "rotated-secret-9981" <<<"$out" "$scratch/alerts" 2>/dev/null && pass "digest reason omits secret" || fail "digest reason/leak"
reset; mkdir -p "$scratch/empty-creds"; touch "$scratch/keep/typesafe.api-key"
out=$(CH_CREDENTIALS_ROOT="$scratch/empty-creds" FAKE_STARTED="$(date -d '-10 min' '+%a %F %T %z')" run)
expect_only not_loaded "mtime fallback flags newer delivery"; grep -q "mtime fallback" <<<"$out" && pass "fallback names mtime" || fail "fallback msg"

reset; FAKE_ACTIVE=failed run >/dev/null; expect_only service_down "inactive unit"
reset; FAKE_HEALTH=502 run >/dev/null; expect_only service_down "healthz 502"
reset; printf 'jev-relay: 200 1ms 1B\njev-relay: 401 1ms 1B\n' >"$scratch/journal"; run >/dev/null; expect_only auth_failure "401 auth failure"
reset; printf 'jev-relay: 502 1ms 1B\njev-relay: 500 1ms 1B\njev-relay: 502 1ms 1B\n' >"$scratch/journal"; run >/dev/null; expect_only call_failure "3x 5xx call failure"
reset; printf 'jev-relay: 502 1ms 1B\njev-relay: 200 1ms 1B\njev-relay: 502 1ms 1B\n' >"$scratch/journal"; run >/dev/null; expect_ok "mixed calls ok"
reset; printf '@inv old\njev-relay: 401 1ms 1B\n@inv now\n' >"$scratch/journal"; FAKE_INV=now run >/dev/null; expect_ok "stale 401 ignored across restart"
reset; printf '@inv old\njev-relay: 200 1ms 1B\n@inv now\njev-relay: 403 1ms 1B\n' >"$scratch/journal"; FAKE_INV=now run >/dev/null; expect_only auth_failure "current 403 fires"

reset; : >"$scratch/home/typesafe.env"; run >/dev/null; expect_only legacy_env "legacy file present"
reset; printf 'EnvironmentFile=%%h/.config/spawn/typesafe.env\n' >"$scratch/units/x.service"; run >/dev/null; expect_only legacy_env "unit names legacy env"
reset; printf '# typesafe.env\n  ; typesafe.env\n' >"$scratch/units/x.service"; run >/dev/null; expect_ok "comments naming legacy env ok"
reset; printf '[Service]\nEnvironmentFile=/x\nLoadCredential=typesafe.api-key:/run/keep/typesafe.api-key\n' >"$scratch/unit"; run >/dev/null; expect_only legacy_env "relay has EnvironmentFile"
reset; printf '[Service]\nExecStart=relay\n' >"$scratch/unit"; run >/dev/null; expect_only legacy_env "relay missing LoadCredential"

# Episode dedup, clearing, and zero secret leakage
reset; FAKE_ACTIVE=failed run >/dev/null
key=$(sed -n 's/.*"key":"\([^"]*\)".*/\1/p' "$scratch/alerts" | head -1)
printf 'OPEN %s\n' "$key" >>"$scratch/alerts"
FAKE_ACTIVE=failed run >/dev/null; [ "$(fired service_down)" = 1 ] && pass "open alert deduped" || fail "dedup"
run >/dev/null; [ "$(cleared service_down)" = 1 ] && pass "alert cleared on recovery" || fail "clear"
! grep -q "made-up-test-value" "$scratch/alerts" && pass "no credential value in alerts" || fail "alert leak"

# 2. UDS unix://%t/... health probe + --validate-manifest
uds_dir=$(mktemp -d /tmp/ch-uds.XXXXXX)
mkdir -p "$uds_dir/spawn"
python3 -I - "$uds_dir/spawn/out.sock" <<'PY' &
import os, socket, sys, time
p = sys.argv[1]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.bind(p); s.listen(4); s.settimeout(0.5)
end = time.time() + 15
while time.time() < end:
    try: c, _ = s.accept()
    except socket.timeout: continue
    c.recv(4096); c.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"); c.close()
PY
uds_pid=$!
for _ in $(seq 30); do [ -S "$uds_dir/spawn/out.sock" ] && break; sleep 0.1; done
reset
printf 'typesafe.api-key | spawn-node-out.service | unix://%%t/spawn/out.sock|/out/v1/health | spawn-node-out | ~/.config/spawn/typesafe.env | TYPESAFE_API_KEY | -\n' >"$scratch/uds.manifest"
mkdir -p "$scratch/credentials/spawn-node-out.service"
cp -- "$scratch/keep/typesafe.api-key" "$scratch/credentials/spawn-node-out.service/typesafe.api-key"
chmod 600 "$scratch/credentials/spawn-node-out.service/typesafe.api-key"
out=$(XDG_RUNTIME_DIR="$uds_dir" FAKE_REAL_CURL=1 CH_MANIFEST="$scratch/uds.manifest" run)
[ ! -s "$scratch/alerts" ] && grep -q '^credential-health: ok' <<<"$out" && pass "unix://%t UDS health probe passes" || fail "UDS probe ($out)"
kill "$uds_pid" 2>/dev/null || true; wait "$uds_pid" 2>/dev/null || true; uds_pid=""

# --validate-manifest
rc=0; bash "$check" --validate-manifest "$here/credentials.manifest" >/dev/null 2>&1 || rc=$?
[ "$rc" = 0 ] && pass "--validate-manifest accepts repo manifest" || fail "validate repo manifest ($rc)"
rc=0; bash "$check" --validate-manifest "$scratch/uds.manifest" >/dev/null 2>&1 || rc=$?
[ "$rc" = 0 ] && pass "--validate-manifest accepts unix://%t manifest" || fail "validate uds manifest ($rc)"
printf 'bad row only 2 fields | x\n' >"$scratch/bad.manifest"
rc=0; bash "$check" --validate-manifest "$scratch/bad.manifest" >/dev/null 2>&1 || rc=$?
[ "$rc" = 2 ] && pass "--validate-manifest rejects invalid row (rc=2)" || fail "validate bad ($rc)"
rc=0; bash "$check" --validate-manifest >/dev/null 2>&1 || rc=$?
[ "$rc" = 2 ] && pass "--validate-manifest without arg exits 2" || fail "validate noarg ($rc)"

# 3. --audit-keep-migration on real deploy/systemd + synthetic canary + 127.0.0.1:10801 proxy guard
rm -f "$scratch/alerts"
real_json=$(CH_DEPLOY_SYSTEMD_DIR="" CH_UNIT_DIR="" CH_FAKE_ALERTS="$scratch/alerts" SPAWN_DATABASE_URL="" bash "$check" --audit-keep-migration --json)
st=$?
[ "$st" = 0 ] && [ ! -e "$scratch/alerts" ] && jq -e '
  .go_units_pg_isolation.checked == true and .go_units_pg_isolation.ok == true and
  (.counts.total == .counts.keep_managed + .counts.no_secrets + .counts.pending_migration) and
  (.counts.keep_managed == 3 and .counts.no_secrets == 4 and .counts.pending_migration == 22) and
  (.backup_units.total == 8 and .backup_units.restart_guard_ready == 8) and
  (.core_daemon_units.total == 6 and .core_daemon_units.keep_managed == 2 and .core_daemon_units.restart_guard_ready == 6) and
  (.staged_path_units.total == 4 and .staged_path_units.ok == true) and
  (.system_units_audit.checked == true and .system_units_audit.ok == true)
' <<<"$real_json" >/dev/null && pass "--audit-keep-migration --json matches repo baseline" || fail "audit real json ($st)"

real_human=$(CH_DEPLOY_SYSTEMD_DIR="" CH_UNIT_DIR="" SPAWN_DATABASE_URL="" bash "$check" --audit-keep-migration)
grep -q 'go_units_pg_isolation=ok' <<<"$real_human" && grep -q 'summary_k3:' <<<"$real_human" && grep -q 'summary_k4:' <<<"$real_human" \
  && pass "--audit-keep-migration human summary ok" || fail "audit human"

# Synthetic audit: PG isolation leak, canary secret isolation, dead 10801 proxy guard
audit_home=$scratch/ah audit_sys=$scratch/as
mkdir -p "$audit_home/.config/spawn" "$audit_sys/spawn-node-edge.service.d"
printf 'CANARY=audit-canary-9941\n' >"$audit_home/.config/spawn/demo.env"; chmod 600 "$audit_home/.config/spawn/demo.env"
printf '[Service]\nLoadCredential=a.key:/run/keep/a.key\n' >"$audit_sys/spawn-alpha.service"
printf '[Service]\nEnvironmentFile=-%%h/.config/spawn/node-edge.env\n' >"$audit_sys/spawn-node-edge.service"
printf '[Service]\nEnvironment=BAD_DATABASE_URL=postgres://leak\n' >"$audit_sys/spawn-node-edge.service.d/bad.conf"
printf '[Service]\nEnvironment=ALL_PROXY=http://127.0.0.1:10801\n' >"$audit_sys/spawn-proxy-bad.service"
rc=0; syn_json=$(HOME="$audit_home" CH_DEPLOY_SYSTEMD_DIR="$audit_sys" CH_UNIT_DIR="$audit_sys" bash "$check" --audit-keep-migration --json 2>/dev/null) || rc=$?
[ "$rc" -ne 0 ] && ! grep -q "audit-canary-9941" <<<"$syn_json" && jq -e '.go_units_pg_isolation.ok == false and .proxy_topology.ok == false and (.proxy_topology.records | length) >= 1' <<<"$syn_json" >/dev/null \
  && pass "synthetic audit fails closed on PG leak & 10801 proxy, leaks no canary" || fail "synthetic audit ($rc)"

echo "test-credential-health: $passed ok, $fails failed"
[ "$fails" -eq 0 ]
