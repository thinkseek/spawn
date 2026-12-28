#!/usr/bin/env bash
# Offline contract suite for deploy/sync-units.sh and deploy/systemd/*.
# Covers --check/--apply, mode preservation, symlinks/host-local/unlisted
# warnings, no secret printing, read-only refusal, Phase 2 legacy/go-uds
# validation, Wave K4, snapshot drop-ins, spawn-hc, JEV #347, and #348 backup units.
set -euo pipefail

here=$(cd "$(dirname "$0")/.." && pwd)
script=${TEST_SYNC_UNITS_SCRIPT:-$here/deploy/sync-units.sh}
repo_units=$here/deploy/systemd
# shellcheck source=deploy/test-common.sh
. "$here/deploy/test-common.sh"

scratch=$(mktemp -d "${TMPDIR:-/tmp}/test-sync-units.XXXXXX")
trap 'chmod -R u+w "$scratch" 2>/dev/null || true; rm_tree "$scratch"' EXIT

src=$scratch/src units=$scratch/units bin=$scratch/bin
mkdir -p "$src" "$units/spawn-serve.service.d" "$units/spawn-x.service.d" "$bin"
mk_exec "$bin/systemctl" '#!/bin/sh
printf "%s\n" "$*" >>"$SYSTEMCTL_LOG"'
export SYSTEMCTL_LOG=$scratch/systemctl.log SPAWN_UNIT_DIR=$units PATH="$bin:$PATH"

# 1. Core --check / --apply / idempotency / read-only / usage
printf '[Service]\nExecStart=/bin/true\n' >"$src/spawn-same.service"
for u in spawn-changed.service spawn-ro.service spawn-serve.service; do printf '[Service]\nExecStart=/bin/new\n' >"$src/$u"; done
printf '[Timer]\nOnCalendar=hourly\n' >"$src/spawn-changed.timer"
printf '[Path]\nPathChanged=/new\n' >"$src/spawn-changed.path"
printf '[Service]\nExecStart=/bin/absent\n' >"$src/spawn-absent.service"
printf '[Service]\nExecStart=/bin/linked\n' >"$src/spawn-linked.service"
printf '# c\nspawn-local.service\nspawn-x.service.d/50-local.conf\n' >"$src/host-local"

cp "$src/spawn-same.service" "$units/"
printf '[Service]\nExecStart=/bin/old\nEnvironment=PLANTED=never-printed\n' >"$units/spawn-changed.service"
printf '[Service]\nExecStart=/bin/old\n' >"$units/spawn-ro.service"; chmod 444 "$units/spawn-ro.service"
printf '[Timer]\nOnCalendar=daily\n' >"$units/spawn-changed.timer"
printf '[Path]\nPathChanged=/old\n' >"$units/spawn-changed.path"
printf '[Service]\nExecStart=/bin/old\n' >"$units/spawn-serve.service"
printf '[Service]\nExecStart=/bin/elsewhere\n' >"$scratch/elsewhere.service"
ln -s "$scratch/elsewhere.service" "$units/spawn-linked.service"
printf '[Service]\nExecStart=/bin/local\n' >"$units/spawn-local.service"
printf '[Service]\nEnvironment=LOCAL=never-printed\n' >"$units/spawn-x.service.d/50-local.conf"
printf '[Service]\nEnvironment=STRAY=never-printed\n' >"$units/spawn-serve.service.d/stray.conf"
printf '[Service]\nExecStart=/bin/stray\n' >"$units/spawn-stray.service"
printf 'not a unit\n' >"$units/spawn-notes.txt"

snap() { (cd "$units" && find . -printf '%p %m %l\n' | LC_ALL=C sort && find . -type f -exec sha256sum {} + | LC_ALL=C sort); }
before=$(snap); rc=0; bash "$script" --check "$src" >"$scratch/chk.out" 2>&1 || rc=$?
assert_eq "--check exits 1 on drift" "$rc" "1"
assert_eq "--check changes nothing" "$(snap)" "$before"
check "--check calls no systemctl & prints no unit text" bash -c '[ ! -e "$1" ] && ! grep -q never-printed "$2" && grep -q "WARNING host-local and not listed" "$2" && grep -q "symlinks, left alone: spawn-linked.service" "$2"' _ "$SYSTEMCTL_LOG" "$scratch/chk.out"

rc=0; bash "$script" --apply "$src" >"$scratch/app.out" 2>&1 || rc=$?
assert_eq "--apply exits 0" "$rc" "0"
for u in spawn-changed.service spawn-ro.service spawn-changed.timer spawn-changed.path spawn-serve.service; do
  check "--apply synced $u" cmp -s "$src/$u" "$units/$u"
done
check "--apply preserves ro 444, skips absent/symlink/local, daemon-reloads once, try-restarts timer/path only" bash -c '
  [ "$(stat -c %a "$1/spawn-ro.service")" = 444 ] && [ ! -e "$1/spawn-absent.service" ] && [ -L "$1/spawn-linked.service" ] &&
  [ "$(grep -cx -- "--user daemon-reload" "$2")" = 1 ] && grep -qx -- "--user try-restart spawn-changed.timer" "$2" &&
  grep -qx -- "--user try-restart spawn-changed.path" "$2" && ! grep -q "\.service" "$2" && ! grep -q never-printed "$3"' _ "$units" "$SYSTEMCTL_LOG" "$scratch/app.out"

rm -f "$SYSTEMCTL_LOG"; rc=0; bash "$script" --apply "$src" >"$scratch/again.out" 2>&1 || rc=$?
check "--apply again is no-op" bash -c '[ "$1" = 0 ] && [ ! -e "$2" ] && grep -q ": 6 the same, 0 installed$" "$3"' _ "$rc" "$SYSTEMCTL_LOG" "$scratch/again.out"

rm -f "$units/spawn-stray.service" "$units/spawn-serve.service.d/stray.conf"
rc=0; bash "$script" --check "$src" >"$scratch/clean.out" 2>&1 || rc=$?
assert_eq "--check in sync exits 0" "$rc" "0"

if [ "$(id -u)" != 0 ]; then
  printf '[Service]\nExecStart=/bin/newer\n' >"$src/spawn-changed.service"; chmod 555 "$units"
  rc=0; bash "$script" --apply "$src" >"$scratch/ro.out" 2>&1 || rc=$?; chmod 755 "$units"
  assert_eq "--apply unwritable exits 2" "$rc" "2"
fi
rc=0; bash "$script" >/dev/null 2>&1 || rc=$?; assert_eq "no args exits 2" "$rc" "2"
rc=0; bash "$script" --check "$scratch/none" >/dev/null 2>&1 || rc=$?; assert_eq "missing dir exits 2" "$rc" "2"

# 2. Phase 2 legacy/go-uds sync & fail-closed pre-validation
p2_src=$scratch/p2-src p2_units=$scratch/p2-units; mkdir -p "$p2_src" "$p2_units"
for u in spawn-core.service spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do cp "$repo_units/$u" "$p2_src/$u"; done
rc=0; SPAWN_UNIT_DIR="$p2_units" SPAWN_DEPLOY_EDGE_MODE=bogus bash "$script" --check "$p2_src" >/dev/null 2>&1 || rc=$?
assert_eq "invalid EDGE_MODE exits 2" "$rc" "2"
SPAWN_UNIT_DIR="$p2_units" SPAWN_DEPLOY_EDGE_MODE=legacy bash "$script" --apply "$p2_src" >/dev/null 2>&1
check "legacy skips absent Phase 2 units" [ ! -e "$p2_units/spawn-core.service" ]
rm -f "$SYSTEMCTL_LOG"
SPAWN_UNIT_DIR="$p2_units" SPAWN_DEPLOY_EDGE_MODE=go-uds bash "$script" --apply "$p2_src" >"$scratch/p2a.out" 2>&1
check "go-uds installs all 4 Phase 2 units (0644) & reloads once" bash -c '
  [ "$(grep -cx -- "--user daemon-reload" "$2")" = 1 ] &&
  for u in spawn-core.service spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
    cmp -s "$1/$u" "$3/$u" && [ "$(stat -c %a "$3/$u")" = 644 ] || exit 1
  done' _ "$p2_src" "$SYSTEMCTL_LOG" "$p2_units"

for bad in missing-out edge-spawn-env gw-db-url dropin-db-url no-loadcred no-restart-guard; do
  p2_bad=$scratch/b-$bad p2_bu=$scratch/bu-$bad; cp -r "$p2_src" "$p2_bad"; mkdir -p "$p2_bu"; rm -f "$SYSTEMCTL_LOG"
  case "$bad" in
    missing-out) rm -f "$p2_bad/spawn-node-out.service" ;;
    edge-spawn-env) printf 'EnvironmentFile=%s/spawn.env\n# P2_LEAK\n' "$p2_bad" >>"$p2_bad/spawn-node-edge.service" ;;
    gw-db-url) printf 'Environment=SPAWN_DATABASE_URL=P2_LEAK\n' >>"$p2_bad/spawn-node-gw.service" ;;
    dropin-db-url) mkdir -p "$p2_bu/spawn-node-out.service.d"; printf '[Service]\nEnvironment=SPAWN_DATABASE_URL=P2_LEAK\n' >"$p2_bu/spawn-node-out.service.d/99.conf" ;;
    no-loadcred) grep -v '^LoadCredential=' "$p2_bad/spawn-node-out.service" >"$p2_bad/t" && mv "$p2_bad/t" "$p2_bad/spawn-node-out.service" ;;
    no-restart-guard) grep -v '^RestartPreventExitStatus=' "$p2_bad/spawn-node-out.service" >"$p2_bad/t" && mv "$p2_bad/t" "$p2_bad/spawn-node-out.service" ;;
  esac
  rc=0; SPAWN_UNIT_DIR="$p2_bu" SPAWN_DEPLOY_EDGE_MODE=go-uds bash "$script" --apply "$p2_bad" >"$scratch/ref.out" 2>&1 || rc=$?
  assert_eq "go-uds refuses $bad (rc=2)" "$rc" "2"
  assert_not_grep "go-uds leaks no secret ($bad)" "P2_LEAK" "$scratch/ref.out"
done

# 3. Repo unit contracts: host-local, Wave K4, snapshot drop-ins, spawn-hc, JEV #347, #348 backup
has_restart_guard() { awk -F= '/^[[:space:]]*RestartPreventExitStatus[[:space:]]*=/{n=split($2,t,/[[:space:]]+/);for(i=1;i<=n;i++){if(t[i]=="78")a=1;if(t[i]=="243")b=1}} END{exit !(a&&b)}' "$1"; }
check "host-local exists & disjoint from deploy/systemd" bash -c '[ -f "$1/host-local" ] && [ -z "$(sed "s/#.*//" "$1/host-local" | awk "NF{print \$1}" | while read -r n; do [ ! -e "$1/$n" ] || echo "$n"; done)" ]' _ "$repo_units"
check "all deploy/systemd/spawn-* regular files" bash -c 'for f in "$1"/spawn-*; do [ -f "$f" ] && [ ! -L "$f" ] || exit 1; done' _ "$repo_units"
check "spawn-node-gateway uses node-gateway.env, not spawn.env" bash -c 'grep -qxF "EnvironmentFile=%h/.config/spawn/node-gateway.env" "$1" && ! grep -q "spawn\.env" "$1"' _ "$repo_units/spawn-node-gateway.service"
check "deploy.sh syncs units before restart" bash -c 'awk "/sync-units.sh\" --apply/{s=NR} /^restart\$/&&s&&!r{r=NR} END{exit !(s&&r>s)}" "$1"' _ "$here/deploy/deploy.sh"

for u in spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
  check "repo $u has zero spawn.env/DATABASE_URL" bash -c '! grep -qiE "spawn\.env|DATABASE_URL" "$1"' _ "$repo_units/$u"
done
for u in spawn-loop.service spawn-integrate.service spawn-maintenance.service spawn-serve.service spawn-model-relay.service spawn-jev-relay.service; do
  check "Wave K4 $u has RestartPreventExitStatus 78+243" has_restart_guard "$repo_units/$u"
done
check "model-relay & jev-relay use LoadCredential, no EnvironmentFile" bash -c '
  grep -qE "^LoadCredential=deepseek\.api-key:/run/keep/deepseek\.api-key$" "$1/spawn-model-relay.service" &&
  grep -qE "^LoadCredential=typesafe\.api-key:/run/keep/typesafe\.api-key$" "$1/spawn-jev-relay.service" &&
  ! grep -qE "^EnvironmentFile=" "$1/spawn-model-relay.service" "$1/spawn-jev-relay.service"' _ "$repo_units"
check "model-relay path triggers reload oneshot chain" bash -c '
  grep -qxF "Unit=spawn-model-relay-reload.service" "$1/spawn-model-relay.path" &&
  grep -qxF "After=spawn-model-relay.service" "$1/spawn-model-relay-reload.service" &&
  grep -qxF "Type=oneshot" "$1/spawn-model-relay-reload.service" &&
  grep -qxF "ExecStart=/usr/bin/systemctl --user restart spawn-model-relay.service" "$1/spawn-model-relay-reload.service" &&
  grep -qxF "TimeoutStartSec=30s" "$1/spawn-model-relay-reload.service" &&
  ! grep -qE "^\[Install\]" "$1/spawn-model-relay-reload.service"' _ "$repo_units"

for u in spawn-serve.service spawn-core.service; do
  check "repo $u omits unconditional snapshot env & host-local lists drop-in" bash -c '
    ! grep -qE "SPAWN_FEATURE_COVERAGE_SNAPSHOT|SPAWN_FEATURE_REGISTRY" "$1/$2" &&
    sed "s/#.*//" "$1/host-local" | awk "NF{print \$1}" | grep -qxF "$2.d/50-feature-coverage-snapshot.conf"' _ "$repo_units" "$u"
done

# spawn-hc contract
check "spawn-hc.service ExecStart, Restart=always, KillMode=process, no secrets" bash -c '
  grep -qE "^ExecStart=%h/\.local/share/spawn-rsi/bin/spawn-hc serve$" "$1" &&
  grep -qx "Restart=always" "$1" && grep -qx "KillMode=process" "$1" &&
  ! grep -qiE "EnvironmentFile|spawn\.env|DATABASE_URL|token|secret|password" "$1"' _ "$repo_units/spawn-hc.service"
if command -v systemd-analyze >/dev/null 2>&1; then
  hcv=$scratch/hc-home; mk_exec "$hcv/.local/share/spawn-rsi/bin/spawn-hc" '#!/bin/sh
exit 0'
  check "spawn-hc.service passes systemd-analyze verify" bash -c 'HOME="$1" systemd-analyze verify "$2" >/dev/null 2>&1' _ "$hcv" "$repo_units/spawn-hc.service"
fi

# JEV #347 path->reload->service chain (Jev host vs non-Jev host)
jev_src=$scratch/jev-src jev_u=$scratch/jev-u jev_other=$scratch/jev-o; mkdir -p "$jev_src" "$jev_u" "$jev_other"
cp "$repo_units/spawn-jev-relay.service" "$repo_units/spawn-jev-relay.path" "$repo_units/spawn-jev-relay-reload.service" "$jev_src/"
printf '[Service]\nExecStart=old\n' >"$jev_u/spawn-jev-relay.service"
printf '[Path]\nPathChanged=/run/keep/typesafe.api-key\nUnit=spawn-jev-relay.service\n' >"$jev_u/spawn-jev-relay.path"
rm -f "$SYSTEMCTL_LOG"
SPAWN_UNIT_DIR="$jev_u" bash "$script" --apply "$jev_src" >"$scratch/jev.out" 2>&1
check "JEV #347 installs reload oneshot & enables path on Jev host" bash -c '
  cmp -s "$1/spawn-jev-relay-reload.service" "$2/spawn-jev-relay-reload.service" &&
  grep -qxF "Unit=spawn-jev-relay-reload.service" "$2/spawn-jev-relay.path" &&
  grep -qxF -- "--user enable --now spawn-jev-relay.path" "$3" &&
  ! grep -q "try-restart spawn-jev-relay-reload.service" "$3"' _ "$jev_src" "$jev_u" "$SYSTEMCTL_LOG"
rm -f "$SYSTEMCTL_LOG"
SPAWN_UNIT_DIR="$jev_other" bash "$script" --apply "$jev_src" >/dev/null 2>&1
check "JEV #347 skips non-Jev host completely" bash -c '[ ! -e "$1/spawn-jev-relay-reload.service" ] && [ ! -e "$2" ]' _ "$jev_other" "$SYSTEMCTL_LOG"

# model-relay path->reload->service chain (model host vs non-model host)
mod_src=$scratch/mod-src mod_u=$scratch/mod-u mod_other=$scratch/mod-o; mkdir -p "$mod_src" "$mod_u" "$mod_other"
cp "$repo_units/spawn-model-relay.service" "$repo_units/spawn-model-relay.path" "$repo_units/spawn-model-relay-reload.service" "$mod_src/"
printf '[Service]\nExecStart=old\n' >"$mod_u/spawn-model-relay.service"
printf '[Path]\nPathChanged=/run/keep/deepseek.api-key\nUnit=spawn-model-relay.service\n' >"$mod_u/spawn-model-relay.path"
rm -f "$SYSTEMCTL_LOG"
SPAWN_UNIT_DIR="$mod_u" bash "$script" --apply "$mod_src" >/dev/null 2>&1
check "model-relay reload chain installed & path enabled" bash -c '
  cmp -s "$1/spawn-model-relay-reload.service" "$2/spawn-model-relay-reload.service" &&
  grep -qxF -- "--user enable --now spawn-model-relay.path" "$3" &&
  ! grep -q "try-restart spawn-model-relay-reload.service" "$3"' _ "$mod_src" "$mod_u" "$SYSTEMCTL_LOG"
rm -f "$SYSTEMCTL_LOG"
SPAWN_UNIT_DIR="$mod_other" bash "$script" --apply "$mod_src" >/dev/null 2>&1
check "model-relay chain skips non-model host" bash -c '[ ! -e "$1/spawn-model-relay-reload.service" ] && [ ! -e "$2" ]' _ "$mod_other" "$SYSTEMCTL_LOG"

# #348 six backup verify/drill units
pg_gate=%h/.local/share/spawn-rsi/controllers/spawn/deploy/backup/pg-client-check.sh
for bu in spawn-backup-verify.service spawn-backup-restore-drill.service \
  spawn-backup-restore-drill-controllers.service spawn-backup-restore-drill-missions.service \
  spawn-backup-restore-drill-sync.service spawn-backup-restore-drill-transcripts.service; do
  check "#348 $bu has MemoryMax=2G, TMPDIR=/data/tmp, pg-client-check, 78/243 & host-local drop-in" bash -c '
    grep -qxF "MemoryMax=2G" "$1/$2" && grep -qxF "Environment=TMPDIR=/data/tmp" "$1/$2" &&
    grep -qF "ExecStartPre=$3" "$1/$2" &&
    sed "s/#.*//" "$1/host-local" | awk "NF{print \$1}" | grep -qxF "$2.d/50-pg17-client.conf"' _ "$repo_units" "$bu" "$pg_gate"
  check "#348 $bu 78/243 guard" has_restart_guard "$repo_units/$bu"
done
check "#348 pg-client-check.sh regular executable" bash -c '[ -f "$1" ] && [ ! -L "$1" ] && [ -x "$1" ]' _ "$here/deploy/backup/pg-client-check.sh"

# Control-plane user units carry namespace-free kernel hardening compatible
# with systemd 241..255 user instances (no PrivateTmp/RestrictSUIDSGID).
for cp_unit in spawn-serve.service spawn-core.service spawn-node-gateway.service \
  spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
  check "control-plane $cp_unit sets NoNewPrivileges=yes and LockPersonality=yes" bash -c '
    grep -qxF "NoNewPrivileges=yes" "$1/$2" && grep -qxF "LockPersonality=yes" "$1/$2"' _ "$repo_units" "$cp_unit"
done

echo "sync-units: $passed passed, $failures failed"
[ "$failures" -eq 0 ] && echo "sync-units: all cases pass"
[ "$failures" -eq 0 ]
