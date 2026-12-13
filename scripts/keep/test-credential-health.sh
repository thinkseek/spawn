#!/bin/bash
# Fault tests for credential-health.sh. Everything is made up and lives in a scratch folder:
# a fake /run/keep, fake systemctl/journalctl/curl on PATH, and a file standing in for the
# alert store. It never touches the real HOME, the real units, any credential or the database.
set -u
here=$(cd "$(dirname "$0")" && pwd)
check=$here/credential-health.sh
scratch=$(mktemp -d) || exit 2
[ -n "$scratch" ] && [ -d "$scratch" ] || exit 2
case $scratch in "$HOME"|"$HOME"/.config*|/run/keep*) echo "refusing scratch $scratch"; exit 2 ;; esac
uds_dir=""
uds_pid=""
cleanup() {
  [ -n "${uds_pid-}" ] && kill "$uds_pid" >/dev/null 2>&1 && wait "$uds_pid" 2>/dev/null || true
  [ -n "${uds_dir-}" ] && rm -rf -- "$uds_dir"
  rm -rf -- "$scratch"
}
trap cleanup EXIT
fails=0
pass() { printf 'ok   %s\n' "$1"; }
fail() { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }

bin=$scratch/bin; mkdir -p "$bin" "$scratch/keep" "$scratch/units" "$scratch/home"
cat >"$bin/systemctl" <<'EOF'
#!/bin/bash
case "$*" in
  *is-active*) u=${!#}; if [ -n "${FAKE_UNIT_STATES-}" ] && [ -f "$FAKE_UNIT_STATES/$u" ]; then cat "$FAKE_UNIT_STATES/$u"; else echo "$FAKE_ACTIVE"; fi ;;
  *is-failed*) u=${!#}; if [ -n "${FAKE_UNIT_FAILED-}" ] && [ -f "$FAKE_UNIT_FAILED/$u" ]; then cat "$FAKE_UNIT_FAILED/$u"; else echo "${FAKE_FAILED-}"; fi ;;
  *" -p Type "*) echo "${FAKE_TYPE-}" ;;
  *ExecMainStartTimestamp*) echo "$FAKE_STARTED" ;;
  *InvocationID*) echo "${FAKE_INV-}" ;;
  # FAKE_UNITS (unset in the first cases): a folder of spawn-* unit texts, drop-ins included, as
  # `systemctl --user cat` shows them; any other unit is the relay's ($FAKE_UNIT).
  *list-unit-files*) [ -n "${FAKE_UNITS-}" ] && ls "$FAKE_UNITS" ;;
  *" cat "*) u=${!#}; if [ -n "${FAKE_UNITS-}" ] && [ -f "$FAKE_UNITS/$u" ]; then cat "$FAKE_UNITS/$u"; else cat "$FAKE_UNIT"; fi ;;
esac
EOF
cat >"$bin/journalctl" <<'EOF'
#!/bin/bash
# "@inv <id>" lines mark a relay start; asked for one invocation, print only that run's lines.
want=""; for a in "$@"; do case $a in _SYSTEMD_INVOCATION_ID=*) want=${a#*=} ;; esac; done
if [ -n "$want" ]; then awk -v w="$want" '/^@inv /{on=($2==w); next} on' "$FAKE_JOURNAL"
else grep -v '^@inv ' "$FAKE_JOURNAL"; fi
EOF
cat >"$bin/curl" <<'EOF'
#!/bin/bash
if [ "${FAKE_REAL_CURL-}" = 1 ]; then
  exec /usr/bin/curl "$@"
fi
printf '%s' "$FAKE_HEALTH"
EOF
chmod +x "$bin"/*

# The early fault-class cases drive the checker through run() with a single-row
# typesafe manifest in the scratch tree. The committed
# scripts/keep/credentials.manifest now carries two live rows (typesafe plus the
# Wave K1 deepseek.api-key row); the multi-row check path is covered by
# reset2/run2 and by the committed-manifest Wave K1 case below. run2/run_uds
# override CH_MANIFEST for their own scratch manifests.
cat >"$scratch/typesafe-only.manifest" <<'EOF'
# scratch single-row manifest for the typesafe fault-class cases
typesafe.api-key | spawn-jev-relay.service | http://127.0.0.1:8790/healthz | jev-relay | ~/.config/spawn/typesafe.env | TYPESAFE_API_KEY | -
EOF

good_unit() {
  printf '[Service]\nLoadCredential=typesafe.api-key:/run/keep/typesafe.api-key\nExecStart=/usr/bin/python3 relay\n' >"$scratch/unit"
}
reset() {
  rm -f "$scratch/alerts" "$scratch/home/typesafe.env" "$scratch/units"/*
  printf 'made-up-test-value' >"$scratch/keep/typesafe.api-key"; chmod 600 "$scratch/keep/typesafe.api-key"
  touch -d '-10 min' "$scratch/keep/typesafe.api-key"
  # The loaded credential copy systemd places in the unit's credentials
  # directory at start; reset makes it byte-identical to the delivery (the
  # healthy state). CH_CREDENTIALS_ROOT points the check at this tree.
  mkdir -p "$scratch/credentials/spawn-jev-relay.service"
  cp -- "$scratch/keep/typesafe.api-key" \
    "$scratch/credentials/spawn-jev-relay.service/typesafe.api-key"
  chmod 600 "$scratch/credentials/spawn-jev-relay.service/typesafe.api-key"
  good_unit
  printf 'jev-relay: 200 600ms 5000B\n' >"$scratch/journal"
  export FAKE_ACTIVE=active FAKE_STARTED="$(date -d '-5 min' '+%a %F %T %z')" FAKE_HEALTH=200 CH_UPTIME_S=100000
}
run() {
  PATH="$bin:$PATH" HOME="$scratch/home" FAKE_UNIT="$scratch/unit" FAKE_JOURNAL="$scratch/journal" \
    CH_KEEP_DIR="$scratch/keep" CH_LEGACY_FILE="$scratch/home/typesafe.env" CH_UNIT_DIR="$scratch/units" \
    CH_CREDENTIALS_ROOT="${CH_CREDENTIALS_ROOT:-$scratch/credentials}" \
    CH_MANIFEST="${CH_MANIFEST:-$scratch/typesafe-only.manifest}" \
    CH_FAKE_ALERTS="$scratch/alerts" bash "$check"
}
fired() { grep -c "\"type\":\"alert.fired\".*credential_health:typesafe.api-key:$1:" "$scratch/alerts" 2>/dev/null; }
cleared() { grep -c "\"type\":\"alert.cleared\".*credential_health:typesafe.api-key:$1:" "$scratch/alerts" 2>/dev/null; }
expect_only() { # expect_only <class>: exactly one alert fired, of that class
  local n; n=$(grep -c '"type":"alert.fired"' "$scratch/alerts" 2>/dev/null)
  [ "$n" = 1 ] && [ "$(fired "$1")" = 1 ] && pass "$2" || { fail "$2"; cat "$scratch/alerts" 2>/dev/null; }
}

reset; out=$(run)
[ ! -s "$scratch/alerts" ] && grep -q '^credential-health: ok' <<<"$out" && pass "healthy: no alert" || fail "healthy: no alert"

reset; rm "$scratch/keep/typesafe.api-key"; CH_UPTIME_S=300 run >/dev/null
[ ! -s "$scratch/alerts" ] && pass "delivery missing within the boot grace: no alert" || fail "boot grace"
reset; rm "$scratch/keep/typesafe.api-key"; CH_UPTIME_S=300 FAKE_ACTIVE=failed FAKE_HEALTH=000 run >/dev/null
[ ! -s "$scratch/alerts" ] && pass "after a reboot: relay failed, no key, within the grace: no alert" || fail "reboot grace"
reset; rm "$scratch/keep/typesafe.api-key"; FAKE_ACTIVE=failed FAKE_HEALTH=000 run >/dev/null
[ "$(grep -c '"type":"alert.fired"' "$scratch/alerts")" = 2 ] && [ "$(fired delivery_missing)" = 1 ] && [ "$(fired service_down)" = 1 ] && pass "relay failed, no key, after the grace: delivery_missing and service_down" || fail "after the grace, relay failed"
reset; rm "$scratch/keep/typesafe.api-key"; run >/dev/null; expect_only delivery_missing "delivery missing after the grace"
reset; chmod 644 "$scratch/keep/typesafe.api-key"; run >/dev/null; expect_only delivery_missing "delivery with a wrong mode"
reset; : >"$scratch/keep/typesafe.api-key"; run >/dev/null; expect_only delivery_missing "empty delivery"

# Issue #347: not_loaded is a SHA-256 digest comparison, not an mtime rule.
# A same-bytes rewrite with a newer mtime (the old false-alarm shape) stays
# healthy because the loaded copy has the same digest.
reset
touch "$scratch/keep/typesafe.api-key"
out=$(FAKE_STARTED="$(date -d '-10 min' '+%a %F %T %z')" run)
[ ! -s "$scratch/alerts" ] && grep -q '^credential-health: ok' <<<"$out" &&
  pass "same-bytes re-delivery with a newer mtime: digests match, no not_loaded (mtime false alarm fixed)" ||
  { fail "same-bytes mtime rewrite should be healthy"; cat "$scratch/alerts" 2>/dev/null; }

# A real rotation: the delivered bytes change while the unit's loaded copy
# (systemd's credentials directory at start) stays the old key -> not_loaded
# with digest evidence, and the rotated secret value never appears.
reset
printf 'rotated-typesafe-key-value-9981\n' >"$scratch/keep/typesafe.api-key"
chmod 600 "$scratch/keep/typesafe.api-key"
out=$(run)
expect_only not_loaded "rotated delivered key differs from the loaded digest: not_loaded"
grep -q "differs from the spawn-jev-relay.service loaded credential digest" <<<"$out" &&
  pass "not_loaded reason compares the delivered and loaded SHA-256 prefixes" ||
  fail "digest comparison reason missing: $out"
! grep -q "rotated-typesafe-key-value-9981" <<<"$out" "$scratch/alerts" 2>/dev/null &&
  pass "digest evidence never prints or records the rotated secret value" ||
  fail "rotated secret leaked into output or alerts"

# When the loaded credential copy is not visible (CH_CREDENTIALS_ROOT empty),
# the mtime heuristic remains as a fallback and its reason says so.
reset
mkdir -p "$scratch/empty-credentials"
touch "$scratch/keep/typesafe.api-key"
out=$(CH_CREDENTIALS_ROOT="$scratch/empty-credentials" \
  FAKE_STARTED="$(date -d '-10 min' '+%a %F %T %z')" run)
expect_only not_loaded "no visible loaded copy: the mtime fallback still flags a newer delivery"
grep -q "mtime fallback" <<<"$out" && pass "fallback not_loaded reason names the mtime heuristic" ||
  fail "mtime fallback wording missing: $out"

reset; FAKE_ACTIVE=failed run >/dev/null; expect_only service_down "relay unit not active"
reset; FAKE_HEALTH=502 run >/dev/null; expect_only service_down "healthz not 200"

reset; printf 'jev-relay: 200 1ms 1B\njev-relay: 401 1ms 1B\n' >"$scratch/journal"; run >/dev/null
expect_only auth_failure "provider refused the key (401)"
reset; printf 'jev-relay: 502 1ms 1B\njev-relay: 500 1ms 1B\njev-relay: 502 1ms 1B\n' >"$scratch/journal"; run >/dev/null
expect_only call_failure "3 failed calls in a row"
reset; printf 'jev-relay: 502 1ms 1B\njev-relay: 200 1ms 1B\njev-relay: 502 1ms 1B\n' >"$scratch/journal"; run >/dev/null
[ ! -s "$scratch/alerts" ] && pass "one success among failures: no call alert" || fail "mixed calls"
reset; printf 'jev-relay: 502 1ms 1B\njev-relay: 500 1ms 1B\n' >"$scratch/journal"; run >/dev/null
[ ! -s "$scratch/alerts" ] && pass "only 2 failed calls so far: no call alert" || fail "fewer than 3 calls"
reset; printf '@inv old\njev-relay: 401 1ms 1B\n@inv now\n' >"$scratch/journal"; FAKE_INV=now run >/dev/null
[ ! -s "$scratch/alerts" ] && pass "old relay run's 401, restarted with no call yet: no auth alert" || fail "stale 401 across a restart"
reset; printf '@inv old\njev-relay: 200 1ms 1B\n@inv now\njev-relay: 403 1ms 1B\n' >"$scratch/journal"; FAKE_INV=now run >/dev/null
expect_only auth_failure "running relay's 403: auth alert"

reset; : >"$scratch/home/typesafe.env"; run >/dev/null; expect_only legacy_env "legacy file back"
reset; printf 'EnvironmentFile=%%h/.config/spawn/typesafe.env\n' >"$scratch/units/x.service"; run >/dev/null
expect_only legacy_env "a unit names typesafe.env"
reset; printf '# typesafe.env\n  ; typesafe.env\n' >"$scratch/units/x.service"; run >/dev/null
[ ! -s "$scratch/alerts" ] && pass "unit comments (#/;) naming typesafe.env: no legacy_env" || fail "comment-only legacy_env"
reset; printf '# comment\nExecStart=echo typesafe.env\n' >"$scratch/units/x.service"; run >/dev/null
expect_only legacy_env "non-comment line naming typesafe.env still fires legacy_env"
reset; printf '[Service]\nEnvironmentFile=/x\nLoadCredential=typesafe.api-key:/run/keep/typesafe.api-key\n' >"$scratch/unit"; run >/dev/null
expect_only legacy_env "relay unit has an EnvironmentFile"
reset; printf '[Service]\nExecStart=relay\n' >"$scratch/unit"; run >/dev/null
expect_only legacy_env "relay unit lost its LoadCredential"

# Episodes: an open alert is not fired twice, and is cleared when the fault ends.
reset; FAKE_ACTIVE=failed run >/dev/null
key=$(sed -n 's/.*"key":"\([^"]*\)".*/\1/p' "$scratch/alerts" | head -1)
printf 'OPEN %s\n' "$key" >>"$scratch/alerts"
FAKE_ACTIVE=failed run >/dev/null
[ "$(fired service_down)" = 1 ] && pass "open alert not fired again" || fail "open alert not fired again"
run >/dev/null
[ "$(cleared service_down)" = 1 ] && grep -q "alert.cleared.*$key" "$scratch/alerts" && pass "cleared when the fault ends" || fail "cleared"

# Nothing it prints or records holds the made-up value.
reset; rm "$scratch/keep/typesafe.api-key"; out=$(run)
printf 'made-up-test-value' >"$scratch/keep/typesafe.api-key"; chmod 600 "$scratch/keep/typesafe.api-key"
FAKE_STARTED="$(date -d '-20 min' '+%a %F %T %z')" out2=$(run)
! grep -q made-up-test-value <<<"$out$out2" && ! grep -q made-up-test-value "$scratch/alerts" &&
  pass "no credential value in output or records" || fail "value leaked"

# --- The manifest (issue 98): several rows, unit drop-ins, a scanner's source, unit drift ---
# A second, made-up row (demo.token: no unit, a legacy file and keys, a scanner source), beside the
# relay's; spawn-* units as systemctl shows them in $scratch/fakeunits (one with spawn.env's
# EnvironmentFile=, as live: no fault); deploy/systemd stand-in in $scratch/deploy.
reset2() {
  rm -rf "$scratch/units"/*
  reset
  rm -rf "$scratch/fakeunits" "$scratch/home/.config" "$scratch/deploy" "$scratch/keep/demo.token"
  mkdir -p "$scratch/fakeunits" "$scratch/home/.config/spawn" "$scratch/deploy"
  printf 'made-up-demo-value' >"$scratch/keep/demo.token"; chmod 600 "$scratch/keep/demo.token"
  touch -d '-10 min' "$scratch/keep/demo.token"
  : >"$scratch/home/.config/spawn/demo-scan.env"
  printf '[Service]\nEnvironmentFile=%%h/.local/share/spawn-rsi/spawn.env\n' >"$scratch/fakeunits/spawn-credential-health.service"
  { printf '# made-up rows\n\n'
    printf 'typesafe.api-key | spawn-jev-relay.service | http://127.0.0.1:8790/healthz | jev-relay | ~/.config/spawn/typesafe.env | TYPESAFE_API_KEY | -\n'
    printf 'demo.token|-|-|-|~/.config/spawn/demo.env|DEMO_TOKEN,DEMO_SECRET|~/.config/spawn/demo-scan.env\n'
  } >"$scratch/manifest"
}
run2() { CH_MANIFEST="$scratch/manifest" FAKE_UNITS="$scratch/fakeunits" run; }
n_fired() { local n; n=$(grep -c "\"type\":\"alert.fired\".*credential_health:$1" "$scratch/alerts" 2>/dev/null); echo "${n:-0}"; }
expect_fired() { # expect_fired <name> <subject:class>...: exactly these alerts fired
  local want=$# name=$1 s; shift; want=$((want - 1))
  for s in "$@"; do [ "$(n_fired "$s:")" = 1 ] || { fail "$name"; cat "$scratch/alerts" 2>/dev/null; return; }; done
  [ "$(n_fired "")" = "$want" ] && pass "$name" || { fail "$name"; cat "$scratch/alerts" 2>/dev/null; }
}

reset2; out=$(run2)
[ ! -s "$scratch/alerts" ] && [ "$(grep -c '^credential-health: ok: ' <<<"$out")" = 2 ] &&
  pass "two rows healthy, another unit's EnvironmentFile=spawn.env: no alert, an ok line each" || fail "two rows healthy"
reset2; rm "$scratch/keep/demo.token"; run2 >/dev/null
expect_fired "second row's Keep file gone, its scanner source there: delivery_missing on its own subject" demo.token:delivery_missing
reset2; rm "$scratch/keep/demo.token" "$scratch/home/.config/spawn/demo-scan.env"; run2 >/dev/null
expect_fired "scanner source and its Keep twin both gone: scanner_source too" demo.token:delivery_missing demo.token:scanner_source
reset2; rm "$scratch/keep/demo.token" "$scratch/home/.config/spawn/demo-scan.env"; CH_UPTIME_S=300 run2 >/dev/null
expect_fired "scanner source and Keep twin gone within the boot grace: no alert"
reset2; : >"$scratch/home/.config/spawn/demo.env"; run2 >/dev/null
expect_fired "second row's legacy file back: legacy_env on its subject only" demo.token:legacy_env
reset2; printf '# /u/spawn-loop.service\n[Service]\nExecStart=x\n\n# /u/spawn-loop.service.d/env.conf\n[Service]\nEnvironmentFile=-%%h/.config/spawn/demo.env\n' \
  >"$scratch/fakeunits/spawn-loop.service"; run2 >/dev/null
expect_fired "a spawn-* unit's drop-in loads a legacy file (systemctl cat): legacy_env" demo.token:legacy_env
reset2; mkdir -p "$scratch/units/spawn-serve.service.d"
printf '[Service]\nEnvironmentFile=%%h/.config/spawn/typesafe.env\n' >"$scratch/units/spawn-serve.service.d/override.conf"; run2 >/dev/null
expect_fired "a drop-in file in the unit folder names typesafe.env: legacy_env" typesafe.api-key:legacy_env
reset2; printf '[Service]\nEnvironment=A=1 "DEMO_SECRET=made-up-demo-value"\n' >"$scratch/fakeunits/spawn-serve.service"; out=$(run2)
expect_fired "a spawn-* unit sets a legacy key by Environment=: legacy_env" demo.token:legacy_env
! grep -q made-up-demo-value <<<"$out" && ! grep -q made-up-demo-value "$scratch/alerts" &&
  pass "the Environment= value is in no output or record" || fail "Environment= value leaked"
reset2; printf '[Service]\nEnvironment=NOT_DEMO_SECRET=1 DEMO_TOKENS=2\n' >"$scratch/fakeunits/spawn-serve.service"; run2 >/dev/null
expect_fired "longer names holding a legacy key's name: no alert"

reset2; printf '[Unit]\n' >"$scratch/deploy/spawn-a.service"; cp "$scratch/deploy/spawn-a.service" "$scratch/units/"
printf '[Unit]\n' >"$scratch/deploy/spawn-b.timer"; printf 'x\n' >"$scratch/units/spawn-own.service"
CH_DEPLOY_SYSTEMD_DIR="$scratch/deploy" run2 >/dev/null
expect_fired "unit drift opt-in, installed units as deployed (one not installed, one not deployed): none"
printf '[Unit]\nDescription=edited\n' >"$scratch/units/spawn-a.service"; CH_DEPLOY_SYSTEMD_DIR="$scratch/deploy" run2 >/dev/null
expect_fired "an installed unit differs from deploy/systemd: unit_drift" spawn-units:unit_drift
key=$(sed -n 's/.*"key":"\(credential_health:spawn-units:unit_drift:[0-9]*\)".*/\1/p' "$scratch/alerts" | head -1)
printf 'OPEN %s\n' "$key" >>"$scratch/alerts"; run2 >/dev/null
! grep -q 'alert.cleared.*unit_drift' "$scratch/alerts" && pass "drift not opted in: its open alert left alone" || fail "drift touched without opt-in"
cp "$scratch/deploy/spawn-a.service" "$scratch/units/"; CH_DEPLOY_SYSTEMD_DIR="$scratch/deploy" run2 >/dev/null
grep -q "alert.cleared.*$key" "$scratch/alerts" && pass "drift mended: unit_drift cleared" || fail "drift cleared"

reset2; printf 'demo.token|-|-|-|-|-\n' >>"$scratch/manifest"; out=$(run2); st=$?
[ "$st" = 2 ] && [ ! -s "$scratch/alerts" ] && grep -q 'nothing checked' <<<"$out" &&
  pass "a manifest row without 7 fields: refused (exit 2), nothing checked" || fail "bad manifest row"
reset2; out=$(CH_MANIFEST="$scratch/none" run); st=$?
[ "$st" = 2 ] && [ ! -s "$scratch/alerts" ] && pass "no manifest: refused (exit 2)" || fail "no manifest"
reset2; out=$(CH_MANIFEST="$scratch/fakeunits" run 2>&1); st=$?
[ "$st" = 2 ] && [ ! -s "$scratch/alerts" ] && grep -q 'nothing checked' <<<"$out" &&
  pass "a folder as the manifest: refused (exit 2), nothing checked" || fail "a folder as the manifest"
bad_row() { # bad_row <name> <row>: a manifest whose second row is <row> is refused
  reset2; printf '%s\n' "$2" >>"$scratch/manifest"; out=$(run2 2>&1); st=$?
  [ "$st" = 2 ] && [ ! -s "$scratch/alerts" ] && grep -q 'nothing checked' <<<"$out" && pass "$1" || fail "$1"
}
bad_row "the reserved id spawn-units: refused" 'spawn-units|-|-|-|-|-|-'
bad_row "a health URL that is a curl option (-K/...): refused" 'demo.other|spawn-x.service|-K/tmp/x|-|-|-|-'
bad_row "a legacy file ending in /: refused" 'demo.other|-|-|-|~/.config/spawn/|-|-'
bad_row "an inline # comment in a row: refused" 'demo.other|-|-|-|-|-|~/.config/spawn/x.env # note'
rows=$(grep -v '^[[:space:]]*\(#\|$\)' "$here/credentials.manifest")
[ "$(wc -l <<<"$rows")" = 2 ] &&
  grep -q '^typesafe\.api-key[[:space:]]*| spawn-jev-relay\.service | http://127\.0\.0\.1:8790/healthz' <<<"$rows" &&
  grep -q '| ~/\.config/spawn/typesafe\.env | TYPESAFE_API_KEY | -$' <<<"$rows" &&
  grep -q '^deepseek\.api-key[[:space:]]*| spawn-model-relay\.service | http://127\.0\.0\.1:8791/healthz | model-relay | ~/\.config/spawn/model-relay\.env | DEEPSEEK_API_KEY | -$' <<<"$rows" &&
  pass "the committed manifest holds the two live Keep rows: typesafe by spawn-jev-relay and Wave K1 deepseek by spawn-model-relay" || fail "the manifest's live rows"
real_manifest_val=$(CH_FAKE_ALERTS="$scratch/alerts" bash "$check" --validate-manifest "$here/credentials.manifest" 2>&1)
[ "$?" -eq 0 ] && grep -q 'manifest ok: 2 row(s) valid' <<<"$real_manifest_val" &&
  pass "--validate-manifest accepts the committed 2-row credentials.manifest (Wave K1 active)" ||
  fail "committed credentials.manifest validation ($real_manifest_val)"

# --- Issue #98 hardening: unix:// UDS health probe, EnvironmentFile= rollback, Go units PG isolation ---
uds_dir=$(mktemp -d /tmp/ch-uds.XXXXXX) || exit 2
python3 -B -I - "$uds_dir/out.sock" "$uds_dir/status" <<'PY' >/dev/null 2>&1 &
import os, socketserver, sys
sock_path, status_file = sys.argv[1], sys.argv[2]
try:
    os.unlink(sock_path)
except FileNotFoundError:
    pass
class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        line = self.rfile.readline(4096).decode("ascii", errors="replace").strip()
        while self.rfile.readline(4096) not in (b"\r\n", b"\n", b""):
            pass
        parts = line.split()
        req_path = parts[1] if len(parts) >= 2 else ""
        if req_path != "/out/v1/health":
            code, reason, body = "404", "Not Found", b'{"error":"not found"}\n'
        else:
            code = open(status_file).read().strip() if os.path.exists(status_file) else "503"
            reason = "OK" if code == "200" else "Service Unavailable"
            body = b'{"status":"ok"}\n' if code == "200" else b'{"error":"down"}\n'
        resp = (
            f"HTTP/1.1 {code} {reason}\r\n"
            f"Content-Type: application/json\r\n"
            f"Content-Length: {len(body)}\r\n"
            f"Connection: close\r\n\r\n"
        ).encode() + body
        self.wfile.write(resp)
class UnixHTTPServer(socketserver.UnixStreamServer):
    allow_reuse_address = True
srv = UnixHTTPServer(sock_path, Handler)
srv.serve_forever()
PY
uds_pid=$!
for _ in $(seq 1 40); do [ -S "$uds_dir/out.sock" ] && break; sleep 0.05; done

setup_uds_manifest() {
  reset2
  printf '200\n' >"$uds_dir/status"
  printf '[Service]\nLoadCredential=typesafe.api-key:/run/keep/typesafe.api-key\nExecStart=/usr/bin/spawn-node front --serve outbound\n' >"$scratch/unit"
  # The UDS row's unit is spawn-node-out.service: seed its loaded copy too.
  mkdir -p "$scratch/credentials/spawn-node-out.service"
  cp -- "$scratch/keep/typesafe.api-key" \
    "$scratch/credentials/spawn-node-out.service/typesafe.api-key"
  chmod 600 "$scratch/credentials/spawn-node-out.service/typesafe.api-key"
  printf 'typesafe.api-key | spawn-node-out.service | unix://%s|/out/v1/health | jev-relay | ~/.config/spawn/typesafe.env | TYPESAFE_API_KEY | -\n' \
    "$uds_dir/out.sock" >"$scratch/manifest"
}
run_uds() {
  FAKE_REAL_CURL=1 CH_MANIFEST="$scratch/manifest" CH_HEALTH_URL="" FAKE_UNITS="$scratch/fakeunits" run
}

setup_uds_manifest
out=$(run_uds)
[ ! -s "$scratch/alerts" ] && grep -q '^credential-health: ok: typesafe.api-key' <<<"$out" &&
  pass "unix:// UDS /out/v1/health 200: healthy, no alert" || fail "unix:// UDS /out/v1/health 200"

printf '503\n' >"$uds_dir/status"
out=$(run_uds)
expect_fired "unix:// UDS /out/v1/health 503: service_down" typesafe.api-key:service_down
grep -q '/out/v1/health answered 503' <<<"$out" &&
  pass "unix:// UDS 503 fault names /out/v1/health answered 503" || fail "unix:// UDS fault text ($out)"

key=$(sed -n 's/.*"key":"\(credential_health:typesafe.api-key:service_down:[0-9]*\)".*/\1/p' "$scratch/alerts" | head -1)
printf 'OPEN %s\n' "$key" >>"$scratch/alerts"
printf '200\n' >"$uds_dir/status"
run_uds >/dev/null
grep -q "alert.cleared.*$key" "$scratch/alerts" &&
  pass "unix:// UDS recovered to 200: service_down cleared" || fail "unix:// UDS recovery clear"

# Symlinked UDS socket and %t/ expansion against real curl.
mkdir -p "$scratch/rt/spawn"
ln -s "$uds_dir/out.sock" "$scratch/rt/spawn/sym.sock"
reset2
printf '[Service]\nLoadCredential=typesafe.api-key:/run/keep/typesafe.api-key\nExecStart=/usr/bin/spawn-node front --serve outbound\n' >"$scratch/unit"
printf 'typesafe.api-key | spawn-node-out.service | unix://%%t/spawn/sym.sock|/out/v1/health | jev-relay | ~/.config/spawn/typesafe.env | TYPESAFE_API_KEY | -\n' \
  >"$scratch/manifest"
XDG_RUNTIME_DIR="$scratch/rt" run_uds >/dev/null
expect_fired "unix:// symlinked socket refused: service_down" typesafe.api-key:service_down

kill "$uds_pid" >/dev/null 2>&1 && wait "$uds_pid" 2>/dev/null || true
uds_pid=""
rm -f "$uds_dir/out.sock"
setup_uds_manifest
: >"$scratch/alerts"
run_uds >/dev/null
expect_fired "unix:// missing socket: service_down" typesafe.api-key:service_down

bad_row "unix:// URL missing |<path>: refused" 'demo.other|spawn-x.service|unix:///tmp/missing-path|-|-|-|-'
bad_row "unix:// URL with option injection (-K): refused" 'demo.other|spawn-x.service|unix://-K/tmp/bad|/health|-|-|-|-'
reset2
printf 'demo.token|spawn-node-out.service|unix://%%t/spawn/out.sock|/out/v1/health|-|~/.config/spawn/demo.env|DEMO_TOKEN|-\n' >"$scratch/manifest"
FAKE_ACTIVE=active FAKE_HEALTH=200
CH_MANIFEST="$scratch/manifest" FAKE_UNITS="$scratch/fakeunits" run >/dev/null 2>&1
st=$?
[ "$st" = 0 ] && pass "unix://%t/spawn/out.sock|/out/v1/health manifest syntax accepted" || fail "unix://%t/ manifest syntax refused ($st)"

# Plaintext EnvironmentFile= rollback variants on spawn-* units (#98 item 3).
reset2
printf '[Service]\nEnvironmentFile=-~/.config/spawn/typesafe.env\n' >"$scratch/fakeunits/spawn-loop.service"
run2 >/dev/null
expect_fired "EnvironmentFile=-~/...typesafe.env rollback caught: legacy_env" typesafe.api-key:legacy_env

reset2
printf '[Service]\nEnvironmentFile=%%h/.config/spawn/typesafe.env\n' >"$scratch/fakeunits/spawn-loop.service"
run2 >/dev/null
expect_fired "EnvironmentFile=%h/...typesafe.env rollback caught: legacy_env" typesafe.api-key:legacy_env

reset2
printf '[Service]\n  EnvironmentFile = -%%h/.config/spawn/typesafe.env\n' >"$scratch/fakeunits/spawn-loop.service"
out=$(run2)
expect_fired "indented spaced EnvironmentFile = -%h/... rollback caught: legacy_env" typesafe.api-key:legacy_env
key=$(sed -n 's/.*"key":"\(credential_health:typesafe.api-key:legacy_env:[0-9]*\)".*/\1/p' "$scratch/alerts" | head -1)
printf 'OPEN %s\n' "$key" >>"$scratch/alerts"
rm -f "$scratch/fakeunits/spawn-loop.service"
run2 >/dev/null
grep -q "alert.cleared.*$key" "$scratch/alerts" &&
  pass "EnvironmentFile rollback removed: legacy_env cleared" || fail "EnvironmentFile rollback cleared"

# Go front units (spawn-node-{edge,gw,out}.service) zero spawn.env / DATABASE_URL isolation.
repo_root=$(cd "$here/../.." && pwd)
setup_clean_go_deploy() {
  reset2
  cp "$repo_root/deploy/systemd/spawn-node-edge.service" "$scratch/deploy/"
  cp "$repo_root/deploy/systemd/spawn-node-gw.service" "$scratch/deploy/"
  cp "$repo_root/deploy/systemd/spawn-node-out.service" "$scratch/deploy/"
}

setup_clean_go_deploy
CH_DEPLOY_SYSTEMD_DIR="$scratch/deploy" run2 >/dev/null
expect_fired "clean Go front units under CH_DEPLOY_SYSTEMD_DIR: zero alerts"

setup_clean_go_deploy
printf 'EnvironmentFile=%%h/.local/share/spawn-rsi/spawn.env\n' >>"$scratch/deploy/spawn-node-edge.service"
CH_DEPLOY_SYSTEMD_DIR="$scratch/deploy" run2 >/dev/null
expect_fired "Go edge unit referencing spawn.env: go_unit_pg_isolation" spawn-units:go_unit_pg_isolation
key=$(sed -n 's/.*"key":"\(credential_health:spawn-units:go_unit_pg_isolation:[0-9]*\)".*/\1/p' "$scratch/alerts" | head -1)
printf 'OPEN %s\n' "$key" >>"$scratch/alerts"
cp "$repo_root/deploy/systemd/spawn-node-edge.service" "$scratch/deploy/"
CH_DEPLOY_SYSTEMD_DIR="$scratch/deploy" run2 >/dev/null
grep -q "alert.cleared.*$key" "$scratch/alerts" &&
  pass "Go edge unit spawn.env removed: go_unit_pg_isolation cleared" || fail "go_unit_pg_isolation clear (spawn.env)"

setup_clean_go_deploy
printf '%s\n' 'Environment=SPAWN_DATABASE_URL=postgres://synthetic-value-99' >>"$scratch/deploy/spawn-node-gw.service"
out=$(CH_DEPLOY_SYSTEMD_DIR="$scratch/deploy" run2)
expect_fired "Go gw unit referencing DATABASE_URL: go_unit_pg_isolation" spawn-units:go_unit_pg_isolation
! grep -q 'synthetic-value-99' <<<"$out" && ! grep -q 'synthetic-value-99' "$scratch/alerts" &&
  pass "Go unit DATABASE_URL violation prints no secret value" || fail "Go unit violation leaked value"

setup_clean_go_deploy
mkdir -p "$scratch/units/spawn-node-out.service.d"
printf '%s\n' '[Service]' 'Environment=CUSTOM_DATABASE_URL=postgres://synthetic-dropin' >"$scratch/units/spawn-node-out.service.d/override.conf"
printf 'OPEN credential_health:spawn-units:unit_drift:12345\n' >"$scratch/alerts"
run2 >/dev/null
[ "$(n_fired "spawn-units:go_unit_pg_isolation:")" = 1 ] && ! grep -q 'alert.cleared.*unit_drift' "$scratch/alerts" &&
  pass "installed Go drop-in DATABASE_URL caught even without CH_DEPLOY_SYSTEMD_DIR while leaving unit_drift untouched" || fail "installed Go drop-in isolation"

setup_clean_go_deploy
cp "$repo_root/deploy/systemd/spawn-node-gw.service" "$scratch/units/"
mkdir -p "$scratch/units/spawn-node-gw.service.d"
printf '%s\n' '[Service]' 'EnvironmentFile=%h/.local/share/spawn-rsi/spawn.env' >"$scratch/units/spawn-node-gw.service.d/override.conf"
run2 >/dev/null
expect_fired "installed Go gw drop-in spawn.env caught without CH_DEPLOY_SYSTEMD_DIR: go_unit_pg_isolation" spawn-units:go_unit_pg_isolation
key=$(sed -n 's/.*"key":"\(credential_health:spawn-units:go_unit_pg_isolation:[0-9]*\)".*/\1/p' "$scratch/alerts" | head -1)
printf 'OPEN %s\n' "$key" >>"$scratch/alerts"
rm -f "$scratch/units/spawn-node-gw.service.d/override.conf"
run2 >/dev/null
grep -q "alert.cleared.*$key" "$scratch/alerts" &&
  pass "installed Go gw drop-in spawn.env removed: go_unit_pg_isolation cleared" || fail "go_unit_pg_isolation clear (gw drop-in)"

# Static compliance audit of committed deploy/systemd/spawn-{core,node-edge,node-gw,node-out}.service.
reset2
out=$(CH_DEPLOY_SYSTEMD_DIR="$repo_root/deploy/systemd" run2)
[ ! -s "$scratch/alerts" ] &&
  grep -q 'ok: Go front units (spawn-node-{edge,gw,out}) contain zero spawn.env or DATABASE_URL' <<<"$out" &&
  pass "real repo deploy/systemd Go front units pass credential-health zero-PG audit" || fail "real repo Go units audit"

core_unit=$repo_root/deploy/systemd/spawn-core.service
[ -f "$core_unit" ] &&
  grep -q '^WorkingDirectory=%h/\.local/share/spawn-rsi$' "$core_unit" &&
  grep -q '^EnvironmentFile=%h/\.local/share/spawn-rsi/spawn\.env$' "$core_unit" &&
  grep -q '^Environment=SPAWN_WEB_DIR=' "$core_unit" &&
  grep -q '^Environment=SPAWN_FEATURE_ROOT=' "$core_unit" &&
  ! grep -q '^RuntimeDirectory' "$core_unit" &&
  grep -q '^UMask=0077$' "$core_unit" &&
  ! grep -q '^Type=notify$' "$core_unit" &&
  grep -q '^NotifyAccess=main$' "$core_unit" &&
  grep -q 'spawn serve --ipc --ipc-sock %t/spawn/core\.sock' "$core_unit" &&
  pass "deploy/systemd/spawn-core.service matches Phase 2 IPC & runtime permissions contract" || fail "spawn-core.service static audit"

go_static_ok=1
for u in spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
  p="$repo_root/deploy/systemd/$u"
  [ -f "$p" ] &&
    grep -q '^MemoryMax=[0-9]' "$p" &&
    grep -q '^Environment=GOMEMLIMIT=' "$p" &&
    ! grep -qiE 'spawn\.env|DATABASE_URL' "$p" || go_static_ok=""
done
grep -q -- '--bind-retry-timeout 5s' "$repo_root/deploy/systemd/spawn-node-edge.service" &&
  grep -q -- '--bind-retry-timeout 5s' "$repo_root/deploy/systemd/spawn-node-gw.service" &&
  grep -q '^LoadCredential=typesafe\.api-key:/run/keep/typesafe\.api-key$' "$repo_root/deploy/systemd/spawn-node-out.service" &&
  grep -q '^RestartPreventExitStatus=243 78$' "$repo_root/deploy/systemd/spawn-node-out.service" || go_static_ok=""
[ -n "$go_static_ok" ] &&
  pass "deploy/systemd/spawn-node-{edge,gw,out}.service enforce MemoryMax, GOMEMLIMIT, bind-retry, LoadCredential, zero PG" || fail "spawn-node-*.service static audit"

model_relay_path=$repo_root/deploy/systemd/spawn-model-relay.path
model_relay_svc=$repo_root/deploy/systemd/spawn-model-relay.service
[ -f "$model_relay_path" ] &&
  grep -qxF 'PathChanged=/run/keep/deepseek.api-key' "$model_relay_path" &&
  grep -qxF 'Unit=spawn-model-relay.service' "$model_relay_path" &&
  grep -qxF 'LoadCredential=deepseek.api-key:/run/keep/deepseek.api-key' "$model_relay_svc" &&
  ! grep -q '^EnvironmentFile=' "$model_relay_svc" &&
  grep -qxF 'RestartPreventExitStatus=243 78' "$model_relay_svc" &&
  pass "Wave K1 cutover: spawn-model-relay.path contract preserved and the service loads deepseek.api-key via Keep with the 243 78 guard and no EnvironmentFile" ||
  fail "Wave K1 spawn-model-relay unit/path static audit"

node_edge_path=$repo_root/deploy/systemd/spawn-node-edge.path
node_edge_svc=$repo_root/deploy/systemd/spawn-node-edge.service
[ -f "$node_edge_path" ] &&
  grep -qxF 'PathChanged=/run/keep/spawn-serve.token' "$node_edge_path" &&
  ! grep -q '^PathExists=' "$node_edge_path" &&
  grep -qxF 'Unit=spawn-node-edge.service' "$node_edge_path" &&
  grep -qxF 'WantedBy=default.target' "$node_edge_path" &&
  grep -qxF 'EnvironmentFile=-%h/.config/spawn/node-edge.env' "$node_edge_svc" &&
  ! grep -q '^LoadCredential=' "$node_edge_svc" &&
  ! grep -qiE 'spawn\.env|DATABASE_URL' "$node_edge_svc" &&
  pass "Wave K2 spawn-node-edge.path staged and spawn-node-edge.service preserves live node-edge.env safety and zero-PG isolation" ||
  fail "Wave K2 spawn-node-edge unit/path static audit"

# Wave K3 static audit: spawn-node-gateway.path staged (PathChanged only) + backup RestartPreventExitStatus=78 243 + live unit safety.
gw_path=$repo_root/deploy/systemd/spawn-node-gateway.path
gw_svc=$repo_root/deploy/systemd/spawn-node-gateway.service
k3_static_ok=1
[ -f "$gw_path" ] &&
  grep -qxF 'PathChanged=/run/keep/spawn-node-gateway.database-url' "$gw_path" &&
  ! grep -q '^PathExists=' "$gw_path" &&
  grep -qxF 'Unit=spawn-node-gateway.service' "$gw_path" &&
  grep -qxF 'WantedBy=default.target' "$gw_path" &&
  grep -qxF 'EnvironmentFile=%h/.config/spawn/node-gateway.env' "$gw_svc" &&
  ! grep -q '^LoadCredential=' "$gw_svc" || k3_static_ok=""
backup_checked=0
for bu in "$repo_root"/deploy/systemd/spawn-backup*.service; do
  [ -f "$bu" ] || continue
  backup_checked=$((backup_checked + 1))
  grep -qxF 'Type=oneshot' "$bu" &&
    grep -qxF 'EnvironmentFile=%h/.local/share/spawn-rsi/spawn.env' "$bu" &&
    ! grep -q '^LoadCredential=' "$bu" &&
    grep -qE '^RestartPreventExitStatus=.*\b78\b.*\b243\b|^RestartPreventExitStatus=.*\b243\b.*\b78\b' "$bu" || k3_static_ok=""
done
[ "$backup_checked" -eq 8 ] && [ -n "$k3_static_ok" ] &&
  pass "Wave K3 spawn-node-gateway.path staged and 8 spawn-backup*.service units prepare 78/243 while preserving live timer safety" ||
  fail "Wave K3 static unit/path audit (checked=$backup_checked)"

# Wave K3 oneshot & multi-unit monitoring check (inactive oneshot is healthy; failed fires service_down; missing LoadCredential in 1 of 2 units fires legacy_env).
k3_dir=$scratch/k3-live
mkdir -p "$k3_dir/keep" "$k3_dir/home" "$k3_dir/units" "$k3_dir/fakeunits"
printf 'made-up-k3-r2-secret' >"$k3_dir/keep/r2.credentials"; chmod 600 "$k3_dir/keep/r2.credentials"
touch -d '-10 min' "$k3_dir/keep/r2.credentials"
printf '[Unit]\n[Service]\nType=oneshot\nLoadCredential=r2.credentials:/run/keep/r2.credentials\n' >"$k3_dir/fakeunits/spawn-backup.service"
printf '[Unit]\n[Service]\nType=oneshot\nLoadCredential=r2.credentials:/run/keep/r2.credentials\n' >"$k3_dir/fakeunits/spawn-backup-bundle.service"
cat >"$k3_dir/manifest" <<'EOF'
r2.credentials | spawn-backup.service,spawn-backup-bundle.service | - | - | ~/.config/spawn/r2.env | SPAWN_R2_ACCESS_KEY_ID,SPAWN_R2_SECRET_ACCESS_KEY | -
EOF
rm -f "$scratch/alerts"
k3_live_out=$(PATH="$bin:$PATH" HOME="$k3_dir/home" FAKE_ACTIVE=inactive FAKE_FAILED="" FAKE_UNITS="$k3_dir/fakeunits" \
  FAKE_UNIT="$scratch/unit" FAKE_JOURNAL="$scratch/journal" CH_KEEP_DIR="$k3_dir/keep" CH_UNIT_DIR="$k3_dir/units" \
  CH_MANIFEST="$k3_dir/manifest" CH_FAKE_ALERTS="$scratch/alerts" CH_UPTIME_S=100000 bash "$check")
[ "$?" -eq 0 ] && [ ! -s "$scratch/alerts" ] && grep -q 'ok: r2.credentials delivered' <<<"$k3_live_out" &&
  pass "Wave K3 oneshot multi-unit row: inactive resting state is healthy with zero alerts" || fail "Wave K3 oneshot inactive ($k3_live_out)"

mkdir -p "$k3_dir/states"
printf 'inactive\n' >"$k3_dir/states/spawn-backup.service"
printf 'failed\n' >"$k3_dir/states/spawn-backup-bundle.service"
PATH="$bin:$PATH" HOME="$k3_dir/home" FAKE_ACTIVE=inactive FAKE_UNIT_STATES="$k3_dir/states" FAKE_UNITS="$k3_dir/fakeunits" \
  FAKE_UNIT="$scratch/unit" FAKE_JOURNAL="$scratch/journal" CH_KEEP_DIR="$k3_dir/keep" CH_UNIT_DIR="$k3_dir/units" \
  CH_MANIFEST="$k3_dir/manifest" CH_FAKE_ALERTS="$scratch/alerts" CH_UPTIME_S=100000 bash "$check" >/dev/null
grep -q '"type":"alert.fired".*credential_health:r2.credentials:service_down:' "$scratch/alerts" &&
  pass "Wave K3 failed oneshot unit in multi-unit row fires service_down" || fail "Wave K3 failed oneshot"

printf '[Unit]\n[Service]\nType=oneshot\nExecStart=/bin/true\n' >"$k3_dir/fakeunits/spawn-backup-bundle.service"
rm -f "$scratch/alerts"
PATH="$bin:$PATH" HOME="$k3_dir/home" FAKE_ACTIVE=inactive FAKE_UNITS="$k3_dir/fakeunits" \
  FAKE_UNIT="$scratch/unit" FAKE_JOURNAL="$scratch/journal" CH_KEEP_DIR="$k3_dir/keep" CH_UNIT_DIR="$k3_dir/units" \
  CH_MANIFEST="$k3_dir/manifest" CH_FAKE_ALERTS="$scratch/alerts" CH_UPTIME_S=100000 bash "$check" >/dev/null
grep -q '"type":"alert.fired".*credential_health:r2.credentials:legacy_env:' "$scratch/alerts" &&
  ! grep -q 'made-up-k3-r2-secret' "$scratch/alerts" &&
  pass "Wave K3 multi-unit LoadCredential check catches missing LoadCredential in one unit with zero secret leak" || fail "Wave K3 multi-unit LoadCredential"

# --- --validate-manifest dry-run validation (multi-row + unix://%t/..., exit 2 on invalid, zero alerts) ---
rm -f "$scratch/alerts"
cat >"$scratch/valid-multi.manifest" <<'EOF'
# synthetic multi-row manifest for dry-run validation
typesafe.api-key | spawn-node-out.service | unix://%t/spawn/out.sock|/out/v1/health | jev-relay | ~/.config/spawn/typesafe.env | TYPESAFE_API_KEY | -
deepseek.api-key | spawn-model-relay.service | http://127.0.0.1:8791/healthz | model-relay | ~/.config/spawn/model-relay.env | DEEPSEEK_API_KEY | -
EOF
val_out=$(CH_FAKE_ALERTS="$scratch/alerts" bash "$check" --validate-manifest "$scratch/valid-multi.manifest" 2>&1)
[ "$?" -eq 0 ] && grep -q 'manifest ok: 2 row(s) valid' <<<"$val_out" && [ ! -e "$scratch/alerts" ] &&
  pass "--validate-manifest accepts valid multi-row unix://%t + http:// manifest with zero alerts" || fail "--validate-manifest valid ($val_out)"

# Wave K1 two-row manifest shape (jev-relay + model-relay) dry-run validation;
# the same two rows are now the committed scripts/keep/credentials.manifest.
cat >"$scratch/wave-k1.manifest" <<'EOF'
# Wave K1 manifest shape: typesafe.api-key + deepseek.api-key
typesafe.api-key | spawn-jev-relay.service | http://127.0.0.1:8790/healthz | jev-relay | ~/.config/spawn/typesafe.env | TYPESAFE_API_KEY | -
deepseek.api-key | spawn-model-relay.service | http://127.0.0.1:8791/healthz | model-relay | ~/.config/spawn/model-relay.env | DEEPSEEK_API_KEY | -
EOF
k1_out=$(CH_FAKE_ALERTS="$scratch/alerts" bash "$check" --validate-manifest "$scratch/wave-k1.manifest" 2>&1)
[ "$?" -eq 0 ] && grep -q 'manifest ok: 2 row(s) valid' <<<"$k1_out" && [ ! -e "$scratch/alerts" ] &&
  pass "--validate-manifest accepts Wave K1 multi-row manifest (spawn-jev-relay + spawn-model-relay) with zero alerts" || fail "--validate-manifest Wave K1 ($k1_out)"

# Wave K1 ACTIVE periodic check over the committed 2-row manifest: both Keep
# rows healthy with the real committed unit texts as `systemctl cat` output,
# matching delivered/loaded digests, 200 health answers and matching journal
# tags. Made-up values only; nothing live is read.
k1_live=$scratch/k1-live
mkdir -p "$k1_live/keep" "$k1_live/home" "$k1_live/units" \
  "$k1_live/credentials/spawn-jev-relay.service" \
  "$k1_live/credentials/spawn-model-relay.service" "$k1_live/fakeunits"
printf 'made-up-k1-typesafe-value-0001\n' >"$k1_live/keep/typesafe.api-key"
printf 'made-up-k1-deepseek-value-0002\n' >"$k1_live/keep/deepseek.api-key"
chmod 600 "$k1_live/keep/typesafe.api-key" "$k1_live/keep/deepseek.api-key"
touch -d '-10 min' "$k1_live/keep/typesafe.api-key" "$k1_live/keep/deepseek.api-key"
cp -- "$k1_live/keep/typesafe.api-key" "$k1_live/credentials/spawn-jev-relay.service/typesafe.api-key"
cp -- "$k1_live/keep/deepseek.api-key" "$k1_live/credentials/spawn-model-relay.service/deepseek.api-key"
chmod 600 "$k1_live/credentials/spawn-jev-relay.service/typesafe.api-key" \
  "$k1_live/credentials/spawn-model-relay.service/deepseek.api-key"
cp "$repo_root/deploy/systemd/spawn-jev-relay.service" \
   "$repo_root/deploy/systemd/spawn-model-relay.service" "$k1_live/fakeunits/"
printf 'jev-relay: 200 12ms 5000B\nmodel-relay: 200 18ms 4096B\n' >"$k1_live/journal"
rm -f "$scratch/alerts"
k1_live_out=$(PATH="$bin:$PATH" HOME="$k1_live/home" FAKE_ACTIVE=active FAKE_HEALTH=200 \
  FAKE_UNITS="$k1_live/fakeunits" FAKE_UNIT="$scratch/unit" FAKE_JOURNAL="$k1_live/journal" \
  CH_KEEP_DIR="$k1_live/keep" CH_UNIT_DIR="$k1_live/units" \
  CH_MANIFEST="$repo_root/scripts/keep/credentials.manifest" \
  CH_CREDENTIALS_ROOT="$k1_live/credentials" CH_FAKE_ALERTS="$scratch/alerts" CH_UPTIME_S=100000 \
  bash "$check" 2>&1)
k1_live_st=$?
[ "$k1_live_st" -eq 0 ] && [ ! -e "$scratch/alerts" ] &&
  [ "$(grep -c '^credential-health: ok: ' <<<"$k1_live_out")" = 2 ] &&
  grep -qF 'credential-health: ok: deepseek.api-key delivered, loaded by spawn-model-relay.service, healthz 200, no legacy env' <<<"$k1_live_out" &&
  grep -qF 'credential-health: ok: typesafe.api-key delivered, loaded by spawn-jev-relay.service, healthz 200, no legacy env' <<<"$k1_live_out" &&
  ! grep -q 'made-up-k1-' <<<"$k1_live_out" &&
  pass "Wave K1 active periodic check over the committed 2-row manifest: both rows healthy with real unit wiring, zero alerts and no value leak" ||
  fail "Wave K1 active periodic check (rc=$k1_live_st): $k1_live_out"

# Wave K2 staged 3-row manifest (jev-relay + model-relay + node-edge) dry-run validation.
cat >"$scratch/wave-k2.manifest" <<'EOF'
# Wave K2 staged manifest: active typesafe.api-key + Wave K1 deepseek.api-key + Wave K2 spawn-serve.token
typesafe.api-key  | spawn-jev-relay.service   | http://127.0.0.1:8790/healthz | jev-relay   | ~/.config/spawn/typesafe.env    | TYPESAFE_API_KEY  | -
deepseek.api-key  | spawn-model-relay.service | http://127.0.0.1:8791/healthz | model-relay | ~/.config/spawn/model-relay.env | DEEPSEEK_API_KEY  | -
spawn-serve.token | spawn-node-edge.service   | -                             | -           | ~/.config/spawn/node-edge.env   | SPAWN_SERVE_TOKEN | -
EOF
k2_out=$(CH_FAKE_ALERTS="$scratch/alerts" bash "$check" --validate-manifest "$scratch/wave-k2.manifest" 2>&1)
[ "$?" -eq 0 ] && grep -q 'manifest ok: 3 row(s) valid' <<<"$k2_out" && [ ! -e "$scratch/alerts" ] &&
  pass "--validate-manifest accepts Wave K2 3-row manifest (typesafe + deepseek + spawn-serve.token) with zero alerts" || fail "--validate-manifest Wave K2 ($k2_out)"

# Wave K3 staged manifest (Wave K1 + K2 + K3 gateway & multi-unit backup rows) dry-run validation.
cat >"$scratch/wave-k3.manifest" <<'EOF'
typesafe.api-key                | spawn-jev-relay.service                                                                                                    | http://127.0.0.1:8790/healthz | jev-relay   | ~/.config/spawn/typesafe.env     | TYPESAFE_API_KEY                            | -
deepseek.api-key                | spawn-model-relay.service                                                                                                  | http://127.0.0.1:8791/healthz | model-relay | ~/.config/spawn/model-relay.env  | DEEPSEEK_API_KEY                            | -
spawn-serve.token               | spawn-node-edge.service                                                                                                    | -                             | -           | ~/.config/spawn/node-edge.env    | SPAWN_SERVE_TOKEN                           | -
spawn-node-gateway.database-url | spawn-node-gateway.service                                                                                                 | -                             | -           | ~/.config/spawn/node-gateway.env | SPAWN_NODE_GATEWAY_DATABASE_URL             | -
r2.credentials                  | spawn-backup.service,spawn-backup-bundle.service,spawn-backup-verify.service,spawn-backup-restore-drill.service            | -                             | -           | ~/.config/spawn/r2.env           | SPAWN_R2_ACCESS_KEY_ID,SPAWN_R2_SECRET_ACCESS_KEY | -
backup.encryption-key           | spawn-backup.service,spawn-backup-bundle.service,spawn-backup-verify.service,spawn-backup-restore-drill.service            | -                             | -           | ~/.config/spawn/backup.key       | -                                           | -
EOF
k3_out=$(CH_FAKE_ALERTS="$scratch/alerts" bash "$check" --validate-manifest "$scratch/wave-k3.manifest" 2>&1)
[ "$?" -eq 0 ] && grep -q 'manifest ok: 6 row(s) valid' <<<"$k3_out" && [ ! -e "$scratch/alerts" ] &&
  pass "--validate-manifest accepts Wave K3 6-row multi-unit backup manifest with zero alerts" || fail "--validate-manifest Wave K3 ($k3_out)"

printf 'bad.row|only-three-fields|-\n' >"$scratch/invalid.manifest"
val_bad_out=$(CH_FAKE_ALERTS="$scratch/alerts" bash "$check" --validate-manifest "$scratch/invalid.manifest" 2>&1); st=$?
[ "$st" -eq 2 ] && grep -q 'nothing checked' <<<"$val_bad_out" && [ ! -e "$scratch/alerts" ] &&
  pass "--validate-manifest rejects invalid row with exit 2 and zero alerts" || fail "--validate-manifest invalid row ($st: $val_bad_out)"

val_miss_out=$(CH_FAKE_ALERTS="$scratch/alerts" bash "$check" --validate-manifest "$scratch/does-not-exist.manifest" 2>&1); st=$?
[ "$st" -eq 2 ] && [ ! -e "$scratch/alerts" ] &&
  pass "--validate-manifest rejects missing file with exit 2" || fail "--validate-manifest missing ($st)"

val_noarg_out=$(bash "$check" --validate-manifest 2>&1); st=$?
[ "$st" -eq 2 ] &&
  pass "--validate-manifest without path exits 2" || fail "--validate-manifest noarg ($st)"

# --- --audit-keep-migration (real deploy/systemd + synthetic sandbox + canary secret isolation) ---
rm -f "$scratch/alerts"
# The real-tree counts track the pinned deploy/systemd classification at
# 66cfaab (ledger L6-009): 28 non-recursive spawn-*.service units =
# 2 keep_managed + 4 no_secrets + 22 pending_migration. The older
# 27/2/5/20 baseline was the 2026-11-27 snapshot at 372f31a5, before the
# spawn-shadow-observe removal (PR #303; no_secrets 5 -> 4) and the
# spawn-gc (PR #298) + spawn-upgrade-watchdog (PR #247) additions
# (pending_migration 20 -> 22). PR #556 (2026-12-05) adds
# spawn-hc.service, the independent Herdr terminal host: it carries no
# EnvironmentFile / LoadCredential / inline credential and is classified
# no_secrets (4 -> 5), so the tree was 29 = 2 keep_managed + 5
# no_secrets + 22 pending_migration. Issue #347 (2026-12-06) adds
# spawn-jev-relay-reload.service, the oneshot the Jev Keep path triggers to
# restart the relay on re-delivery; it carries no credential directive of
# its own and is classified no_secrets (5 -> 6), so the tree was 30 =
# 2 keep_managed + 6 no_secrets + 22 pending_migration. Wave K1 cutover
# (issue #98, 2026-12-06) switches spawn-model-relay.service from
# EnvironmentFile=model-relay.env to LoadCredential=deepseek.api-key (with
# RestartPreventExitStatus=243 78) and adds the deepseek.api-key manifest
# row and the secret-values KEEP pair: that unit moves pending_migration ->
# keep_managed, so the tree was 30 = 3 keep_managed + 6 no_secrets +
# 21 pending_migration, and core_daemon_units (loop, integrate,
# maintenance, serve, model-relay, jev-relay) is 2/6 keep_managed with
# restart_guard_ready=6. Its Restart=always loop guard is the unit-level
# StartLimit burst, not the 78/243 credential fail-closed pair that only
# units consuming Keep/env credentials emit. The stability patrol unit
# (spawn-ops-patrol.service) is a oneshot using EnvironmentFile=spawn.env
# with RestartPreventExitStatus=78 243 and adds 1 pending_migration (21 -> 22),
# bringing the tree to 31 = 3 keep_managed + 6 no_secrets + 22 pending_migration.
# Removing the unused spawn-agent-presence{,-upload}.service pair takes
# no_secrets 6 -> 4: 29 = 3 keep_managed + 4 no_secrets + 22 pending_migration.
# The Seed bloat patrol (spawn-bloat-audit.service) was removed with its
# one-off audit scripts: pending_migration 23 -> 22, so the committed tree
# holds 29 = 3 keep_managed + 4 no_secrets + 22 pending_migration.
real_audit_json=$(CH_DEPLOY_SYSTEMD_DIR="" CH_UNIT_DIR="" CH_FAKE_ALERTS="$scratch/alerts" \
  SPAWN_DATABASE_URL="" bash "$check" --audit-keep-migration --json)
st=$?
[ "$st" -eq 0 ] && [ ! -e "$scratch/alerts" ] && jq -e '
  .go_units_pg_isolation.checked == true and
  .go_units_pg_isolation.ok == true and
  (.go_units_pg_isolation.violations | length == 0) and
  (.counts.total == .counts.keep_managed + .counts.no_secrets + .counts.pending_migration) and
  (.counts.keep_managed == 3) and
  (.counts.no_secrets == 4) and
  (.counts.pending_migration == 22) and
  (.units | map(select(.unit == "spawn-hc.service" and .status == "no_secrets" and .unit_type == "simple" and (.load_credentials | length == 0) and (.env_files | length == 0) and (.suggested_keep_ids | length == 0))) | length == 1) and
  (.units | map(select(.unit == "spawn-jev-relay-reload.service" and .status == "no_secrets" and .unit_type == "oneshot" and (.load_credentials | length == 0) and (.env_files | length == 0))) | length == 1) and
  (.units | map(select(.unit == "spawn-jev-relay.service" and .status == "keep_managed" and (.load_credentials | index("typesafe.api-key")) != null)) | length == 1) and
  (.units | map(select(.unit == "spawn-node-out.service" and .status == "keep_managed" and (.load_credentials | index("typesafe.api-key")) != null)) | length == 1) and
  (.units | map(select(.unit == "spawn-node-gw.service" and .status == "no_secrets" and (.suggested_keep_ids | length == 0))) | length == 1) and
  (.units | map(select(.unit == "spawn-node-edge.service" and .status == "pending_migration" and (.suggested_keep_ids | index("spawn-serve.token")) != null)) | length == 1) and
  (.units | map(select(.unit == "spawn-model-relay.service" and .status == "keep_managed" and (.load_credentials | index("deepseek.api-key")) != null and (.env_files | length == 0))) | length == 1) and
  (.units | map(select(.unit == "spawn-model-relay.service" and .status == "pending_migration")) | length == 0) and
  (.units | map(select(.unit == "spawn-loop.service" and .status == "pending_migration" and (.env_files | length > 0))) | length == 1) and
  (.backup_units.total == 8 and .backup_units.restart_guard_ready == 8 and .backup_units.keep_managed == 0 and .backup_units.pending_migration == 8) and
  (.core_daemon_units.total == 6 and .core_daemon_units.keep_managed == 2 and .core_daemon_units.pending_migration == 4 and .core_daemon_units.restart_guard_ready == 6) and
  (.units | map(select(.unit == "spawn-loop.service" and .status == "pending_migration" and .restart_guard_ready == true and (.env_files | length > 0))) | length == 1) and
  (.units | map(select(.unit == "spawn-integrate.service" and .status == "pending_migration" and .restart_guard_ready == true and (.env_files | length > 0))) | length == 1) and
  (.units | map(select(.unit == "spawn-maintenance.service" and .unit_type == "oneshot" and .status == "pending_migration" and .restart_guard_ready == true and (.env_files | length > 0))) | length == 1) and
  (.units | map(select(.unit == "spawn-serve.service" and .status == "pending_migration" and .restart_guard_ready == true and (.env_files | length > 0))) | length == 1) and
  (.units | map(select(.unit == "spawn-model-relay.service" and .status == "keep_managed" and .restart_guard_ready == true and (.load_credentials | index("deepseek.api-key")) != null)) | length == 1) and
  (.units | map(select(.unit == "spawn-jev-relay.service" and .status == "keep_managed" and .restart_guard_ready == true)) | length == 1) and
  (.units | map(select(.unit == "spawn-backup-verify.service" and .unit_type == "oneshot" and .restart_guard_ready == true and (.suggested_keep_ids | index("spawn.backup-drill-database-url")) != null)) | length == 1) and
  (.staged_path_units.total == 4 and .staged_path_units.ok == true and (.staged_path_units.path_exists_violations | length == 0) and (.staged_path_units.units | map(select(.unit == "spawn-node-gateway.path" and .safe == true)) | length == 1)) and
  (.system_units_audit.checked == true and .system_units_audit.total == 2 and .system_units_audit.ok == true and (.system_units_audit.violations | length == 0))
' <<<"$real_audit_json" >/dev/null &&
  pass "--audit-keep-migration --json accurately classifies real repo deploy/systemd units" || fail "--audit-keep-migration --json real ($real_audit_json)"

real_audit_human=$(CH_DEPLOY_SYSTEMD_DIR="" CH_UNIT_DIR="" SPAWN_DATABASE_URL="" bash "$check" --audit-keep-migration)
grep -q 'keep_managed.*spawn-jev-relay\.service' <<<"$real_audit_human" &&
  grep -q 'keep_managed.*spawn-node-out\.service' <<<"$real_audit_human" &&
  grep -q 'keep_managed.*spawn-model-relay\.service' <<<"$real_audit_human" &&
  grep -q 'no_secrets.*spawn-node-gw\.service' <<<"$real_audit_human" &&
  grep -q 'pending_migration.*spawn-node-edge\.service' <<<"$real_audit_human" &&
  grep -q 'go_units_pg_isolation=ok' <<<"$real_audit_human" &&
  grep -q 'summary_k3: backup_units=0/8(restart_guard_ready=8) staged_path_units=4(ok) system_units=2(ok)' <<<"$real_audit_human" &&
  grep -q 'summary_k4: core_daemon_units=2/6(restart_guard_ready=6)' <<<"$real_audit_human" &&
  pass "--audit-keep-migration human output summarizes repo units and PG isolation" || fail "--audit-keep-migration human"

# Synthetic sandbox audit directory with canary secret inside referenced .env files.
audit_home=$scratch/audit-home
audit_sys=$scratch/audit-units
mkdir -p "$audit_home/.config/spawn" "$audit_home/.local/share/spawn-rsi" "$audit_sys/spawn-node-edge.service.d"
printf 'CANARY_SECRET=made-up-audit-canary-value-9941\n' >"$audit_home/.config/spawn/demo.env"
printf 'SPAWN_DATABASE_URL=postgres://user:made-up-audit-canary-value-9941@127.0.0.1:5432/db\n' >"$audit_home/.local/share/spawn-rsi/spawn.env"
chmod 600 "$audit_home/.config/spawn/demo.env" "$audit_home/.local/share/spawn-rsi/spawn.env"

cat >"$audit_sys/spawn-alpha-keep.service" <<'EOF'
[Service]
LoadCredential=alpha.key:/run/keep/alpha.key
EOF
cat >"$audit_sys/spawn-node-out.service" <<'EOF'
[Service]
LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key
EnvironmentFile=-%h/.config/spawn/node-out.env
EOF
cat >"$audit_sys/spawn-mixed-pending.service" <<'EOF'
[Service]
LoadCredential=alpha.key:/run/keep/alpha.key
EnvironmentFile=%h/.config/spawn/demo.env
EOF
cat >"$audit_sys/spawn-plain-pending.service" <<'EOF'
[Service]
EnvironmentFile=%h/.local/share/spawn-rsi/spawn.env
EOF
cat >"$audit_sys/spawn-clean.service" <<'EOF'
[Service]
Environment=PATH=/usr/bin:/bin
EOF
cat >"$audit_sys/spawn-node-edge.service" <<'EOF'
[Service]
EnvironmentFile=-%h/.config/spawn/node-edge.env
EOF
cat >"$audit_sys/spawn-node-edge.service.d/bad.conf" <<'EOF'
[Service]
Environment=BAD_DATABASE_URL=postgres://synthetic-dropin-leak
EOF
cat >"$audit_sys/spawn-node-gw.service" <<'EOF'
[Service]
EnvironmentFile=-%h/.config/spawn/node-gw.env
EOF

syn_json=$(HOME="$audit_home" CH_DEPLOY_SYSTEMD_DIR="$audit_sys" CH_FAKE_ALERTS="$scratch/alerts" \
  bash "$check" --audit-keep-migration --json)
syn_human=$(HOME="$audit_home" CH_DEPLOY_SYSTEMD_DIR="$audit_sys" CH_FAKE_ALERTS="$scratch/alerts" \
  bash "$check" --audit-keep-migration)

jq -e '
  .counts.total == 7 and
  .counts.keep_managed == 2 and
  .counts.no_secrets == 2 and
  .counts.pending_migration == 3 and
  .go_units_pg_isolation.checked == true and
  .go_units_pg_isolation.ok == false and
  (.go_units_pg_isolation.violations == ["spawn-node-edge.service"]) and
  (.units | map(select(.unit == "spawn-node-gw.service" and .status == "no_secrets" and (.suggested_keep_ids | length == 0))) | length == 1) and
  (.units | map(select(.unit == "spawn-node-edge.service" and .status == "pending_migration" and (.suggested_keep_ids | index("spawn-serve.token")) != null)) | length == 1) and
  (.units | map(select(.unit == "spawn-mixed-pending.service" and .status == "pending_migration")) | length == 1) and
  (.units | map(select(.unit == "spawn-plain-pending.service" and .status == "pending_migration" and (.suggested_keep_ids | index("spawn.database-url")) != null)) | length == 1)
' <<<"$syn_json" >/dev/null &&
  [ ! -e "$scratch/alerts" ] &&
  pass "--audit-keep-migration classifies synthetic mixed/optional/Go units and writes zero alerts" || fail "--audit-keep-migration synthetic ($syn_json)"

# Also verify go_units_pg_isolation catches spawn-node-gw.service violations in --audit-keep-migration.
mkdir -p "$audit_sys/spawn-node-gw.service.d"
printf '%s\n' '[Service]' 'EnvironmentFile=%h/.local/share/spawn-rsi/spawn.env' >"$audit_sys/spawn-node-gw.service.d/bad.conf"
syn_gw_json=$(HOME="$audit_home" CH_DEPLOY_SYSTEMD_DIR="$audit_sys" CH_FAKE_ALERTS="$scratch/alerts" \
  bash "$check" --audit-keep-migration --json)
jq -e '
  .go_units_pg_isolation.checked == true and
  .go_units_pg_isolation.ok == false and
  (.go_units_pg_isolation.violations == ["spawn-node-edge.service", "spawn-node-gw.service"]) and
  (.units | map(select(.unit == "spawn-node-gw.service" and .status == "pending_migration")) | length == 1)
' <<<"$syn_gw_json" >/dev/null &&
  pass "--audit-keep-migration catches spawn-node-gw.service PG violation" || fail "--audit-keep-migration gw violation ($syn_gw_json)"

! grep -q 'made-up-audit-canary-value-9941' <<<"$syn_json$syn_human$syn_gw_json" &&
  ! grep -q 'synthetic-dropin-leak' <<<"$syn_json$syn_human$syn_gw_json" &&
  pass "--audit-keep-migration never reads or echoes env file contents or canary secrets" || fail "canary leaked in audit"

# Wave K4 synthetic core daemon readiness audit (mixed missing-guard, guarded-pending, keep_managed).
k4_sys=$scratch/audit-k4-units
mkdir -p "$k4_sys"
cat >"$k4_sys/spawn-loop.service" <<'EOF'
[Service]
EnvironmentFile=%h/.local/share/spawn-rsi/spawn.env
EOF
cat >"$k4_sys/spawn-serve.service" <<'EOF'
[Service]
EnvironmentFile=%h/.local/share/spawn-rsi/spawn.env
RestartPreventExitStatus=78 243
EOF
cat >"$k4_sys/spawn-jev-relay.service" <<'EOF'
[Service]
LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key
RestartPreventExitStatus=243 78
EOF

k4_syn_json=$(HOME="$audit_home" CH_DEPLOY_SYSTEMD_DIR="$k4_sys" CH_FAKE_ALERTS="$scratch/alerts" \
  bash "$check" --audit-keep-migration --json)
k4_syn_human=$(HOME="$audit_home" CH_DEPLOY_SYSTEMD_DIR="$k4_sys" CH_FAKE_ALERTS="$scratch/alerts" \
  bash "$check" --audit-keep-migration)

jq -e '
  .core_daemon_units.total == 3 and
  .core_daemon_units.keep_managed == 1 and
  .core_daemon_units.pending_migration == 2 and
  .core_daemon_units.restart_guard_ready == 2 and
  (.units | map(select(.unit == "spawn-loop.service" and .restart_guard_ready == false)) | length == 1) and
  (.units | map(select(.unit == "spawn-serve.service" and .restart_guard_ready == true and .status == "pending_migration")) | length == 1) and
  (.units | map(select(.unit == "spawn-jev-relay.service" and .restart_guard_ready == true and .status == "keep_managed")) | length == 1)
' <<<"$k4_syn_json" >/dev/null &&
  grep -q 'summary_k4: core_daemon_units=1/3(restart_guard_ready=2)' <<<"$k4_syn_human" &&
  [ ! -e "$scratch/alerts" ] &&
  pass "Wave K4 --audit-keep-migration tracks core_daemon_units readiness across synthetic states" || fail "Wave K4 synthetic ($k4_syn_json)"

# --- CODE-1 (L6-003): active-directive proxy guard for the dead 127.0.0.1:10801 literal ---
# The lint lives in --audit-keep-migration only: active Environment= lines carrying the
# literal are violations (JSON proxy_topology + human summary_proxy) and make the audit
# exit non-zero; comment/blank/";" lines (including historical 10801 notes) are exempt.
proxy_audit=$scratch/proxy-audit
mkdir -p "$proxy_audit"

# Case 1: a clean unit with NO active 10801 directive; comment-only mentions (a history
# note and a commented-out proxy directive) must be allowed -> audit ok, rc=0.
cat >"$proxy_audit/spawn-proxy-clean.service" <<'EOF'
[Unit]
Description=CODE-1 proxy lint clean fixture
[Service]
# Historical note: the old dead proxy was http://127.0.0.1:10801 and was removed.
Environment=PATH=/usr/bin:/bin
# Environment=http_proxy=http://127.0.0.1:10801 (commented out; must not be flagged)
ExecStart=/bin/true
EOF
proxy_clean_out=$(CH_DEPLOY_SYSTEMD_DIR="$proxy_audit" bash "$check" --audit-keep-migration --json 2>&1)
proxy_clean_st=$?
if [ "$proxy_clean_st" -eq 0 ] &&
   jq -e '.proxy_topology.ok == true and (.proxy_topology.violations | length == 0) and (.proxy_topology.records | length == 0)' \
     <<<"$proxy_clean_out" >/dev/null; then
  pass "CODE-1 proxy lint case 1: clean unit with comment-only 10801 passes audit (rc=0)"
else
  fail "CODE-1 proxy lint case 1 clean (rc=$proxy_clean_st): $proxy_clean_out"
fi

# Case 2: a unit with an active Environment= line carrying the dead literal -> violation
# JSON naming the unit/file/line/literal (no raw directive text) and a non-zero audit exit.
cat >"$proxy_audit/spawn-proxy-bad.service" <<'EOF'
[Unit]
Description=CODE-1 proxy lint violating fixture
[Service]
Environment=http_proxy=http://127.0.0.1:10801 https_proxy=http://127.0.0.1:10801 HTTP_PROXY=http://127.0.0.1:10801 HTTPS_PROXY=http://127.0.0.1:10801
Environment=no_proxy=127.0.0.1,localhost NO_PROXY=127.0.0.1,localhost
ExecStart=/bin/true
EOF
proxy_bad_out=$(CH_DEPLOY_SYSTEMD_DIR="$proxy_audit" bash "$check" --audit-keep-migration --json 2>&1)
proxy_bad_st=$?
if [ "$proxy_bad_st" -ne 0 ] &&
   jq -e '
     .proxy_topology.ok == false and
     (.proxy_topology.violations == ["spawn-proxy-bad.service"]) and
     (.proxy_topology.records | length == 1) and
     .proxy_topology.records[0].unit == "spawn-proxy-bad.service" and
     .proxy_topology.records[0].file == "spawn-proxy-bad.service" and
     .proxy_topology.records[0].line == 4 and
     .proxy_topology.records[0].dead_proxy_literal == "127.0.0.1:10801" and
     (.proxy_topology.records[0] | has("directive") | not)
   ' <<<"$proxy_bad_out" >/dev/null; then
  pass "CODE-1 proxy lint case 2: active Environment 10801 -> proxy violation JSON and non-zero exit"
else
  fail "CODE-1 proxy lint case 2 bad (rc=$proxy_bad_st): $proxy_bad_out"
fi

# The same guard scans drop-ins: an active 10801 directive in spawn-proxy-bad.service.d/
# is flagged in the human output with relative file:line (without echoing raw Environment=)
# and still exits non-zero.
mkdir -p "$proxy_audit/spawn-proxy-bad.service.d"
cat >"$proxy_audit/spawn-proxy-bad.service.d/override.conf" <<'EOF'
[Service]
Environment=HTTP_PROXY=http://127.0.0.1:10801
EOF
proxy_drop_out=$(CH_DEPLOY_SYSTEMD_DIR="$proxy_audit" bash "$check" --audit-keep-migration 2>&1)
proxy_drop_st=$?
if [ "$proxy_drop_st" -ne 0 ] &&
   grep -qF 'summary_proxy: dead_proxy=127.0.0.1:10801 violation violations=spawn-proxy-bad.service' \
     <<<"$proxy_drop_out" &&
   grep -qF 'PROXY-LINT active 127.0.0.1:10801 in spawn-proxy-bad.service (spawn-proxy-bad.service.d/override.conf:2)' \
     <<<"$proxy_drop_out" &&
   ! grep -qF 'HTTP_PROXY=' <<<"$proxy_drop_out"; then
  pass "CODE-1 proxy lint: active 10801 in a unit drop-in is flagged by file:line without directive echo"
else
  fail "CODE-1 proxy lint drop-in (rc=$proxy_drop_st): $proxy_drop_out"
fi

# Regression case A (canary inline secret): dead proxy + API_TOKEN on one Environment= line
# must never leak the inline credential in JSON or human output.
proxy_canary_dir=$scratch/proxy-canary
mkdir -p "$proxy_canary_dir"
cat >"$proxy_canary_dir/spawn-proxy-canary.service" <<'EOF'
[Service]
Environment=API_TOKEN=canary-inline-proxy-secret-7741 HTTP_PROXY=http://127.0.0.1:10801
EOF
proxy_canary_json=$(CH_DEPLOY_SYSTEMD_DIR="$proxy_canary_dir" bash "$check" --audit-keep-migration --json 2>&1)
proxy_canary_json_st=$?
proxy_canary_human=$(CH_DEPLOY_SYSTEMD_DIR="$proxy_canary_dir" bash "$check" --audit-keep-migration 2>&1)
proxy_canary_human_st=$?
if [ "$proxy_canary_json_st" -ne 0 ] && [ "$proxy_canary_human_st" -ne 0 ] &&
   jq -e '
     .proxy_topology.ok == false and
     (.proxy_topology.records | length == 1) and
     .proxy_topology.records[0].unit == "spawn-proxy-canary.service" and
     .proxy_topology.records[0].file == "spawn-proxy-canary.service" and
     .proxy_topology.records[0].line == 2 and
     .proxy_topology.records[0].dead_proxy_literal == "127.0.0.1:10801"
   ' <<<"$proxy_canary_json" >/dev/null &&
   grep -qF 'PROXY-LINT active 127.0.0.1:10801 in spawn-proxy-canary.service (spawn-proxy-canary.service:2)' \
     <<<"$proxy_canary_human" &&
   ! grep -qF 'canary-inline-proxy-secret-7741' <<<"$proxy_canary_json$proxy_canary_human"; then
  pass "CODE-1 proxy lint canary: never echoes inline secrets on violating Environment= lines"
else
  fail "CODE-1 proxy lint canary (rc=$proxy_canary_json_st/$proxy_canary_human_st): $proxy_canary_json"
fi

# Regression case B (continued Environment= with mid-continuation comment under [Service]):
# must catch the continued literal and report the directive's starting line number.
proxy_cont_dir=$scratch/proxy-continuation
mkdir -p "$proxy_cont_dir"
cat >"$proxy_cont_dir/spawn-proxy-cont.service" <<'EOF'
[Service]
Environment=PATH=/usr/bin \
# comment mid-continuation
  HTTP_PROXY=http://127.0.0.1:10801
ExecStart=/bin/true
EOF
proxy_cont_out=$(CH_DEPLOY_SYSTEMD_DIR="$proxy_cont_dir" bash "$check" --audit-keep-migration --json 2>&1)
proxy_cont_st=$?
if [ "$proxy_cont_st" -ne 0 ] &&
   jq -e '
     .proxy_topology.ok == false and
     (.proxy_topology.violations == ["spawn-proxy-cont.service"]) and
     (.proxy_topology.records | length == 1) and
     .proxy_topology.records[0].line == 2
   ' <<<"$proxy_cont_out" >/dev/null; then
  pass "CODE-1 proxy lint continuation: catches continued [Service] Environment= at start line"
else
  fail "CODE-1 proxy lint continuation (rc=$proxy_cont_st): $proxy_cont_out"
fi

# Regression case C (non-[Service] section + continued ExecStart= argument):
# [Unit] Environment= and Environment= inside a continued ExecStart= must not fail.
proxy_scope_dir=$scratch/proxy-scope
mkdir -p "$proxy_scope_dir"
cat >"$proxy_scope_dir/spawn-proxy-scope.service" <<'EOF'
[Unit]
Description=Non-service Environment and continued ExecStart fixture
Environment=HTTP_PROXY=http://127.0.0.1:10801
[Service]
ExecStart=/usr/bin/env \
  Environment=HTTP_PROXY=http://127.0.0.1:10801 \
  /bin/true
EOF
proxy_scope_out=$(CH_DEPLOY_SYSTEMD_DIR="$proxy_scope_dir" bash "$check" --audit-keep-migration --json 2>&1)
proxy_scope_st=$?
if [ "$proxy_scope_st" -eq 0 ] &&
   jq -e '
     .proxy_topology.ok == true and
     (.proxy_topology.violations | length == 0) and
     (.proxy_topology.records | length == 0)
   ' <<<"$proxy_scope_out" >/dev/null; then
  pass "CODE-1 proxy lint scoping: ignores [Unit] entries and continued ExecStart= args (rc=0)"
else
  fail "CODE-1 proxy lint scoping (rc=$proxy_scope_st): $proxy_scope_out"
fi

# Regression case D1 (escaped trailing \\): ExecStart ending in an even number of
# backslashes does NOT continue onto the following Environment= line (both standalone
# and after an earlier continued physical line).
proxy_esc_bs_dir=$scratch/proxy-esc-backslash
mkdir -p "$proxy_esc_bs_dir/spawn-proxy-esc-bs.service.d"
cat >"$proxy_esc_bs_dir/spawn-proxy-esc-bs.service" <<'EOF'
[Service]
ExecStart=/bin/echo C:\\
Environment=HTTP_PROXY=http://127.0.0.1:10801
EOF
cat >"$proxy_esc_bs_dir/spawn-proxy-esc-bs.service.d/override.conf" <<'EOF'
[Service]
ExecStart=/bin/echo \
  C:\\
Environment=HTTP_PROXY=http://127.0.0.1:10801
EOF
proxy_esc_bs_out=$(CH_DEPLOY_SYSTEMD_DIR="$proxy_esc_bs_dir" bash "$check" --audit-keep-migration --json 2>&1)
proxy_esc_bs_st=$?
if [ "$proxy_esc_bs_st" -ne 0 ] &&
   jq -e '
     .proxy_topology.ok == false and
     (.proxy_topology.violations == ["spawn-proxy-esc-bs.service"]) and
     (.proxy_topology.records | length == 2) and
     .proxy_topology.records[0].file == "spawn-proxy-esc-bs.service" and
     .proxy_topology.records[0].line == 3 and
     .proxy_topology.records[1].file == "spawn-proxy-esc-bs.service.d/override.conf" and
     .proxy_topology.records[1].line == 4
   ' <<<"$proxy_esc_bs_out" >/dev/null; then
  pass "CODE-1 proxy lint escaped backslash: even trailing backslashes do not swallow Environment="
else
  fail "CODE-1 proxy lint escaped backslash (rc=$proxy_esc_bs_st): $proxy_esc_bs_out"
fi

# Regression case D2 (odd trailing \\\): three trailing backslashes remain an
# unescaped continuation onto the following indented ExecStart= argument.
proxy_triple_bs_dir=$scratch/proxy-triple-backslash
mkdir -p "$proxy_triple_bs_dir"
cat >"$proxy_triple_bs_dir/spawn-proxy-triple-bs.service" <<'EOF'
[Service]
ExecStart=/bin/echo C:\\\
  Environment=HTTP_PROXY=http://127.0.0.1:10801
EOF
proxy_triple_bs_out=$(CH_DEPLOY_SYSTEMD_DIR="$proxy_triple_bs_dir" bash "$check" --audit-keep-migration --json 2>&1)
proxy_triple_bs_st=$?
if [ "$proxy_triple_bs_st" -eq 0 ] &&
   jq -e '
     .proxy_topology.ok == true and
     (.proxy_topology.violations | length == 0) and
     (.proxy_topology.records | length == 0)
   ' <<<"$proxy_triple_bs_out" >/dev/null; then
  pass "CODE-1 proxy lint triple backslash: odd trailing backslashes continue ExecStart= (rc=0)"
else
  fail "CODE-1 proxy lint triple backslash (rc=$proxy_triple_bs_st): $proxy_triple_bs_out"
fi

# Regression case E (continued section header [Install]\ + blank line):
# recognizing section headers after logical-line assembly switches out of [Service].
proxy_cont_sec_dir=$scratch/proxy-continued-section
mkdir -p "$proxy_cont_sec_dir"
cat >"$proxy_cont_sec_dir/spawn-proxy-cont-sec.service" <<'EOF'
[Service]
ExecStart=/bin/true
[Install]\

Environment=HTTP_PROXY=http://127.0.0.1:10801
EOF
proxy_cont_sec_out=$(CH_DEPLOY_SYSTEMD_DIR="$proxy_cont_sec_dir" bash "$check" --audit-keep-migration --json 2>&1)
proxy_cont_sec_st=$?
if [ "$proxy_cont_sec_st" -eq 0 ] &&
   jq -e '
     .proxy_topology.ok == true and
     (.proxy_topology.violations | length == 0) and
     (.proxy_topology.records | length == 0)
   ' <<<"$proxy_cont_sec_out" >/dev/null; then
  pass "CODE-1 proxy lint continued section: [Install]\\ + blank line exits [Service] (rc=0)"
else
  fail "CODE-1 proxy lint continued section (rc=$proxy_cont_sec_st): $proxy_cont_sec_out"
fi

# Regression case F (UTF-8 BOM before [Service] and continued [Service]\):
# stripping the UTF-8 BOM before logical-line recognition matches both [Service] headers.
proxy_bom_dir=$scratch/proxy-utf8-bom
mkdir -p "$proxy_bom_dir"
printf '\357\273\277[Service]\nEnvironment=HTTP_PROXY=http://127.0.0.1:10801\n' \
  >"$proxy_bom_dir/spawn-proxy-bom-plain.service"
printf '\357\273\277[Service]\\\n\nEnvironment=HTTP_PROXY=http://127.0.0.1:10801\n' \
  >"$proxy_bom_dir/spawn-proxy-bom-cont.service"
proxy_bom_out=$(CH_DEPLOY_SYSTEMD_DIR="$proxy_bom_dir" bash "$check" --audit-keep-migration --json 2>&1)
proxy_bom_st=$?
if [ "$proxy_bom_st" -ne 0 ] &&
   jq -e '
     .proxy_topology.ok == false and
     (.proxy_topology.violations == ["spawn-proxy-bom-cont.service", "spawn-proxy-bom-plain.service"]) and
     (.proxy_topology.records | length == 2) and
     .proxy_topology.records[0].unit == "spawn-proxy-bom-cont.service" and
     .proxy_topology.records[0].line == 3 and
     .proxy_topology.records[1].unit == "spawn-proxy-bom-plain.service" and
     .proxy_topology.records[1].line == 2
   ' <<<"$proxy_bom_out" >/dev/null; then
  pass "CODE-1 proxy lint UTF-8 BOM: strips BOM on plain and continued [Service] headers"
else
  fail "CODE-1 proxy lint UTF-8 BOM (rc=$proxy_bom_st): $proxy_bom_out"
fi

# Case 3: the committed deploy/systemd tree at the post-fix pin has zero ACTIVE 10801
# directives (the CODE-1 unit edit removed spawn-integrate.service's line; the
# spawn-jev-relay.service / spawn-loop.service 10801 mentions are comments and stay allowed).
proxy_real_json=$(CH_DEPLOY_SYSTEMD_DIR="$repo_root/deploy/systemd" bash "$check" --audit-keep-migration --json 2>&1)
proxy_real_st=$?
if [ "$proxy_real_st" -eq 0 ] &&
   jq -e '.proxy_topology.ok == true and (.proxy_topology.violations | length == 0) and (.proxy_topology.records | length == 0)' \
     <<<"$proxy_real_json" >/dev/null; then
  pass "CODE-1 proxy lint case 3: real deploy/systemd tree post-fix has zero proxy violations (rc=0)"
else
  fail "CODE-1 proxy lint case 3 real tree (rc=$proxy_real_st): $proxy_real_json"
fi
proxy_real_human=$(CH_UNIT_DIR="$repo_root/deploy/systemd" bash "$check" --audit-keep-migration 2>&1)
proxy_real_h_st=$?
if [ "$proxy_real_h_st" -eq 0 ] &&
   grep -qF 'summary_proxy: dead_proxy=127.0.0.1:10801 ok violations=-' <<<"$proxy_real_human" &&
   grep -qF 'go_units_pg_isolation=ok' <<<"$proxy_real_human"; then
  pass "CODE-1 proxy lint case 3: CH_UNIT_DIR real-tree human audit reports proxy ok and exits 0"
else
  fail "CODE-1 proxy lint case 3 human (rc=$proxy_real_h_st): $proxy_real_human"
fi

# --- Issue #98 Pillar 3 hardening: unit-scoped optional env guard, fail-closed audit exit, K2b static check ---
guard_dir=$scratch/guard-units
mkdir -p "$guard_dir/system"
cat >"$guard_dir/spawn-jev-relay.service" <<'EOF'
[Service]
LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key
EnvironmentFile=-%h/.config/spawn/node-out.env
EOF
guard_json=$(CH_DEPLOY_SYSTEMD_DIR="$guard_dir" bash "$check" --audit-keep-migration --json)
guard_st=$?
if [ "$guard_st" -eq 0 ] &&
   jq -e '.counts.keep_managed == 0 and .counts.pending_migration == 1 and (.units | map(select(.unit == "spawn-jev-relay.service" and .status == "pending_migration")) | length == 1)' <<<"$guard_json" >/dev/null; then
  pass "non-Go unit cannot bypass Keep audit with optional node-out.env EnvironmentFile="
else
  fail "non-Go optional env bypass guard (rc=$guard_st): $guard_json"
fi

# Fail-closed non-zero exit on PathExists= or system/ EnvironmentFile= violations.
cat >"$guard_dir/spawn-bad.path" <<'EOF'
[Path]
PathExists=/run/keep/spawn-serve.token
Unit=spawn-node-edge.service
EOF
CH_DEPLOY_SYSTEMD_DIR="$guard_dir" bash "$check" --audit-keep-migration --json >/dev/null 2>&1
guard_path_st=$?
[ "$guard_path_st" -eq 1 ] &&
  pass "--audit-keep-migration exits 1 on PathExists= violation" ||
  fail "--audit-keep-migration PathExists exit ($guard_path_st)"
rm -f "$guard_dir/spawn-bad.path"

cat >"$guard_dir/system/spawn-sys-bad.service" <<'EOF'
[Service]
EnvironmentFile=%h/.local/share/spawn-rsi/spawn.env
EOF
CH_DEPLOY_SYSTEMD_DIR="$guard_dir" bash "$check" --audit-keep-migration --json >/dev/null 2>&1
guard_sys_st=$?
[ "$guard_sys_st" -eq 1 ] &&
  pass "--audit-keep-migration exits 1 on system/ EnvironmentFile= violation" ||
  fail "--audit-keep-migration system/ violation exit ($guard_sys_st)"

# Keep K2b static file guard in periodic check (mode 0600, non-empty, non-symlink; zero value leak).
k2b_keep=$scratch/k2b-keep
k2b_alerts=$scratch/k2b-alerts
mkdir -p "$k2b_keep"
printf 'k1\n' >"$k2b_keep/typesafe.api-key"
chmod 600 "$k2b_keep/typesafe.api-key"
printf 'k2\n' >"$k2b_keep/deepseek.api-key"
chmod 600 "$k2b_keep/deepseek.api-key"
printf 'SYNTHETIC_K2B_SECRET=k2b-canary-value-8831\n' >"$k2b_keep/orb.spawn.env"
chmod 644 "$k2b_keep/orb.spawn.env"
: >"$k2b_alerts"
k2b_out=$(PATH="$bin:$PATH" HOME="$scratch/home" \
  CH_KEEP_DIR="$k2b_keep" CH_UNIT_DIR="$scratch/units" CH_CREDENTIALS_ROOT="$scratch/no-creds" \
  CH_UPTIME_S=2000 CH_BOOT_GRACE_S=900 CH_FAKE_ALERTS="$k2b_alerts" \
  FAKE_ACTIVE=active FAKE_STARTED="2020-01-01 00:00:00 UTC" FAKE_HTTP=200 \
  bash "$check" 2>&1)
if grep -q 'FAULT keep_k2b_static: spawn-units:.*orb.spawn.env' <<<"$k2b_out" &&
   grep -q '"subject":"spawn-units".*"class":"keep_k2b_static"' "$k2b_alerts" &&
   ! grep -q 'k2b-canary-value-8831' <<<"$k2b_out$(cat "$k2b_alerts")"; then
  pass "Keep K2b static file with mode 0644 fires keep_k2b_static alert without leaking bytes"
else
  fail "Keep K2b static bad-mode alert ($k2b_out)"
fi

chmod 600 "$k2b_keep/orb.spawn.env"
k2b_open_key=$(sed -n 's/^RECORD.*"key":"\([^"]*keep_k2b_static[^"]*\)".*/\1/p' "$k2b_alerts" | head -n 1)
printf 'OPEN %s\n' "$k2b_open_key" >"$k2b_alerts"
k2b_ok_out=$(PATH="$bin:$PATH" HOME="$scratch/home" \
  CH_KEEP_DIR="$k2b_keep" CH_UNIT_DIR="$scratch/units" CH_CREDENTIALS_ROOT="$scratch/no-creds" \
  CH_UPTIME_S=2000 CH_BOOT_GRACE_S=900 CH_FAKE_ALERTS="$k2b_alerts" \
  FAKE_ACTIVE=active FAKE_STARTED="2020-01-01 00:00:00 UTC" FAKE_HTTP=200 \
  bash "$check" 2>&1)
if grep -q 'ok: Keep K2b static files' <<<"$k2b_ok_out" &&
   grep -q '"type":"alert.cleared".*"class":"keep_k2b_static"' "$k2b_alerts"; then
  pass "Keep K2b static file restored to mode 0600 clears keep_k2b_static alert"
else
  fail "Keep K2b static clear ($k2b_ok_out)"
fi

echo "$fails failed"
[ "$fails" -eq 0 ]
