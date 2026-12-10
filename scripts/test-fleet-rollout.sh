#!/usr/bin/env bash
# Hermetic mock-SSH / fake-host tests for scripts/fleet-rollout.sh.
#
# No real SSH, network, or host is touched: a fake `ssh` executor runs each
# remote command string locally inside per-host fake roots (gcp-edge, orb)
# with per-host mock systemctl/curl and fixture RSI layouts. The real
# deploy/self-upgrade.sh is exercised on the fake hosts (via a symlink into
# this checkout), so the orchestration wiring is tested against the actual
# upgrade script. Covers:
#   A. tag/option argument validation (exit 2)
#   B. --dry-run prints the ordered plan and never invokes ssh
#   C. full happy rollout: gcp control-plane (contract gate) before orb
#      aarch64 worker, ancestor-preserving commit-tree missions FF, 3-slot
#      controller update/verify, `spawn mission moved`, final alignment,
#      and token/DSN secrecy
#   D. gcp failure aborts fail-closed: orb is never contacted
#   E. missions anchor 08838425 not an ancestor -> phase fails closed before
#      the controller steps
#
# Offline and zero-side-effect outside its mktemp scratch (removed with
# Python shutil.rmtree per the N252 scratch convention).

set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
fleet_sh=$repo/scripts/fleet-rollout.sh

failures=0
passed=0
pass() { printf 'ok   %s\n' "$*"; passed=$((passed + 1)); }
fail() { printf 'FAIL %s\n' "$*"; failures=$((failures + 1)); }
check() {
  local what=$1
  shift
  if "$@"; then pass "$what"; else fail "$what"; fi
}
jq_ok() { jq -e "$1" "$2" >/dev/null; }

scratch=$(mktemp -d "${TMPDIR:-/tmp}/fleet-rollout-test.XXXXXX")
if [ -n "${FLEET_TEST_KEEP_SCRATCH:-}" ]; then
  echo "FLEET_TEST_SCRATCH=$scratch"
else
  cleanup() {
    python3 -I - "$scratch" <<'PY'
import os, shutil, stat, sys
root = sys.argv[1]
def on_error(func, path, exc_info):
    try:
        os.chmod(path, stat.S_IRWXU)
        func(path)
    except Exception:
        pass
shutil.rmtree(root, onerror=on_error)
PY
  }
  trap cleanup EXIT
fi

mock_bin=$scratch/mocks
mkdir -p "$mock_bin"

TARGET_FULL=$(git -C "$repo" rev-parse HEAD)
ANCHOR_FULL=$(git -C "$repo" rev-parse 08838425)
TAG="v0.1.1458-${TARGET_FULL:0:8}"
H_V1=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
FLEET_DSN_CANARY='postgres://fleetowner:CANARY_FLEET_DSN_PW@db.fleet.internal:5432/spawn'
FLEET_TOKEN_CANARY='CANARY_FLEET_GCP_TOKEN_9f8e7d6c'

# -----------------------------------------------------------------------------
# Mock systemctl: enough of the user-systemd contract for the real
# self-upgrade control-plane and worker flows.
# -----------------------------------------------------------------------------
cat >"$mock_bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
state_dir=${MOCK_SYSCTL_STATE:?}
log_file=${MOCK_EVENTS_LOG:?}
mkdir -p "$state_dir"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --user) shift ;;
    --job-mode=*) shift ;;
    --job-mode) shift 2 ;;
    *) break ;;
  esac
done
cmd=${1-}
shift || true
norm() {
  case $1 in
    *.service | *.socket | *.path | *.timer | *.target) printf '%s\n' "$1" ;;
    *) printf '%s.service\n' "$1" ;;
  esac
}
load_state() {
  if [ -f "$state_dir/loadstate.$1" ]; then cat "$state_dir/loadstate.$1";
  elif [[ "$1" == *.socket || "$1" == *.path ]]; then echo not-found;
  else echo loaded; fi
}
active_state() {
  local unit=$1
  if [ -f "$state_dir/activestate.$unit" ]; then cat "$state_dir/activestate.$unit";
  elif [ -f "$state_dir/active.$unit" ]; then cat "$state_dir/active.$unit";
  else echo active; fi
}
case "$cmd" in
  show)
    prop=""
    unit=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        -p) prop=$2; shift 2 ;;
        --value) shift ;;
        *) unit=$(norm "$1"); shift ;;
      esac
    done
    [ ! -f "$state_dir/fail_show.$unit" ] || exit 1
    case "$prop" in
      ActiveState) active_state "$unit" ;;
      SubState)
        if [ -f "$state_dir/substate.$unit" ]; then cat "$state_dir/substate.$unit"; else echo running; fi
        ;;
      Result)
        if [ -f "$state_dir/result.$unit" ]; then cat "$state_dir/result.$unit"; else echo success; fi
        ;;
      NRestarts)
        if [ -f "$state_dir/nrestarts.$unit" ]; then cat "$state_dir/nrestarts.$unit"; else echo 0; fi
        ;;
      LoadState) load_state "$unit" ;;
      ExecStartPre)
        if [ -f "$state_dir/execstartpre.$unit" ]; then cat "$state_dir/execstartpre.$unit"; else echo ""; fi
        ;;
      FragmentPath | DropInPaths) echo "" ;;
      *) echo "" ;;
    esac
    ;;
  is-active)
    [ "${1-}" = "--quiet" ] && shift || true
    unit=$(norm "${1-}")
    [ "$(active_state "$unit")" = active ]
    ;;
  restart | start)
    unit=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --job-mode=*) shift ;;
        --job-mode) shift 2 ;;
        *) unit=$(norm "$1"); shift ;;
      esac
    done
    printf 'systemctl:%s:%s\n' "$cmd" "$unit" >>"$log_file"
    [ ! -f "$state_dir/fail_restart.$unit" ] || exit 1
    echo active >"$state_dir/active.$unit"
    echo active >"$state_dir/activestate.$unit"
    echo running >"$state_dir/substate.$unit"
    echo success >"$state_dir/result.$unit"
    echo 0 >"$state_dir/nrestarts.$unit"
    if [ -n "${MOCK_RSI_DIR-}" ] && [ -L "$MOCK_RSI_DIR/current" ]; then
      readlink -- "$MOCK_RSI_DIR/current" >"$state_dir/unitver.$unit"
    fi
    ;;
  stop)
    units=()
    for u in "$@"; do units+=("$(norm "$u")"); done
    printf 'systemctl:stop:%s\n' "${units[*]}" >>"$log_file"
    for unit in "${units[@]}"; do
      [ ! -f "$state_dir/fail_stop.$unit" ] || exit 1
      echo inactive >"$state_dir/active.$unit"
      echo inactive >"$state_dir/activestate.$unit"
      echo dead >"$state_dir/substate.$unit"
      echo success >"$state_dir/result.$unit"
    done
    ;;
  daemon-reload) printf 'systemctl:daemon-reload\n' >>"$log_file" ;;
  *) printf 'systemctl:%s:%s\n' "$cmd" "$*" >>"$log_file" ;;
esac
EOF
chmod 755 "$mock_bin/systemctl"

# -----------------------------------------------------------------------------
# Mock curl: HTTP codes + release-bound Feature Map JSON bodies keyed to the
# active unit version (like the real serve reading current/). Honors -o.
# -----------------------------------------------------------------------------
cat >"$mock_bin/curl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
state_dir=${MOCK_SYSCTL_STATE:?}
log_file=${MOCK_EVENTS_LOG:?}
argv_log=${MOCK_CURL_ARGV_LOG:-}
url=""
out_file=""
for arg in "$@"; do url=$arg; done
if [ -n "$argv_log" ]; then printf '%s\n' "$*" >>"$argv_log"; fi
prev=""
for arg in "$@"; do
  if [ "$prev" = "-o" ] || [ "$prev" = "--output" ]; then out_file=$arg; prev=""; continue; fi
  case "$arg" in -o | --output) prev=$arg ;; -o*) out_file=${arg#-o} ;; esac
done
printf 'curl:%s\n' "$url" >>"$log_file"
head=0000000000000000000000000000000000000000
if [ -n "${MOCK_RSI_DIR:-}" ] && [ -f "$state_dir/unitver.spawn-serve.service" ]; then
  tag=$(basename "$(cat "$state_dir/unitver.spawn-serve.service")" 2>/dev/null || true)
  lf="$MOCK_RSI_DIR/releases/$tag/feature-landings.json"
  if [ -n "$tag" ] && [ -f "$lf" ]; then
    h=$(jq -r '.head // empty' "$lf" 2>/dev/null || true)
    [[ "$h" =~ ^[0-9a-f]{40}$ ]] && head=$h
  fi
fi
code=200
body=""
case "$url" in
  *"/api/features/truth"*)
    body=$(jq -cn --arg h "$head" \
      '{schema_version:1,snapshot_head:$h,registry_sha256:"00",purity:{schema_version:1,clean:true,counts:{},findings:[]}}')
    ;;
  *"/api/features"*)
    body=$(jq -cn --arg h "$head" \
      '{generated_at_ms:1,live_anchor:{head:$h,ok:true},main_landings:{state:"read",path:"/mock/feature-landings.json",head:$h,cards:12},missions:[]}')
    ;;
  *":18096"*) code=404 ;;
  *":8787"*) code=200 ;;
esac
if [ -n "$out_file" ]; then printf '%s' "$body" >"$out_file"; elif [ -n "$body" ]; then printf '%s' "$body"; fi
printf '%s' "$code"
EOF
chmod 755 "$mock_bin/curl"

# -----------------------------------------------------------------------------
# Mock ssh: map <host> to $MOCK_FLEET_ROOT/<host>, give it a fake HOME and the
# per-host mock state, and EXECUTE the remote command string locally (so the
# real self-upgrade/git/controller wiring runs against the fake host). Logs
# one single-line record per invocation (newlines flattened).
# -----------------------------------------------------------------------------
cat >"$mock_bin/ssh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
root=${MOCK_FLEET_ROOT:?}
mock_bin=${MOCK_BIN:?}
host=""
cmd=""
args=("$@")
i=0
while [ "$i" -lt "${#args[@]}" ]; do
  a=${args[$i]}
  case "$a" in
    -o) i=$((i + 1)) ;;
    -o*) ;;
    -*) ;;
    *)
      if [ -z "$host" ]; then host=$a; else cmd=$a; fi
      ;;
  esac
  i=$((i + 1))
done
[ -n "$host" ] || { echo "mock-ssh: no host argument" >&2; exit 2; }
hroot="$root/$host"
mkdir -p "$hroot/home" "$hroot/sysctl-state"
log="$root/ssh.log"
printf 'ssh:%s:%s\n' "$host" "${cmd//$'\n'/|}" >>"$log"
export HOME="$hroot/home"
export MOCK_SYSCTL_STATE="$hroot/sysctl-state"
export MOCK_EVENTS_LOG="$hroot/events.log"
export MOCK_CURL_ARGV_LOG="$hroot/curl-argv.log"
export MOCK_RSI_DIR="$HOME/.local/share/spawn-rsi"
export PATH="$mock_bin:$hroot/bin:$PATH"
mkdir -p "$MOCK_SYSCTL_STATE"
if [ -n "$cmd" ]; then
  exec bash -c "$cmd"
fi
EOF
chmod 755 "$mock_bin/ssh"

# write_spawn_stub <path> <tag>: a fake release `spawn` that logs every call
# and answers `node list --json` with five active nodes.
write_spawn_stub() {
  local path=$1 tag=$2
  cat >"$path" <<EOF
#!/usr/bin/env bash
set -euo pipefail
echo "spawn:$tag:\$*" >>"\${MOCK_EVENTS_LOG:?}"
if [ "\${1-}" = "node" ] && [ "\${2-}" = "list" ] && [ "\${3-}" = "--json" ]; then
  cat <<'JSON'
[
  {"name":"gcp-edge","status":"active","state":"active"},
  {"name":"orb-1","status":"active","state":"active"},
  {"name":"orb-2","status":"active","state":"active"},
  {"name":"n199","status":"active","state":"active"},
  {"name":"mac24","status":"active","state":"active"}
]
JSON
fi
exit 0
EOF
  chmod 0755 "$path"
}

# write_controller_mock <dir>: fake deploy/controller.sh recording update/verify.
write_controller_mock() {
  local deploy_dir=$1
  mkdir -p "$deploy_dir"
  cat >"$deploy_dir/controller.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "controller:$*" >>"${MOCK_EVENTS_LOG:?}"
cmd=${1-}
case "$cmd" in
  update)
    name=${2-}
    live=${SPAWN_LIVE:-$HOME/.local/share/spawn-rsi}
    mkdir -p "$live/controllers"
    ln -sfn "spawn-$4" "$live/controllers/$name" 2>/dev/null || true
    ;;
  verify)
    echo "controller-verify-ok:${2-}" >>"${MOCK_EVENTS_LOG:?}"
    ;;
esac
exit 0
EOF
  chmod 0755 "$deploy_dir/controller.sh"
}

# seed_rsi_v1 <home-rsi> <kind>: create a v1 release + current/previous/bin
# symlinks so an upgrade has a valid predecessor. kind=control|worker.
seed_rsi_v1() {
  local rsi=$1 kind=$2
  mkdir -p "$rsi/releases/v1" "$rsi/bin"
  write_spawn_stub "$rsi/releases/v1/spawn" v1
  printf '{"schema_version":1,"head":"%s","cards":[]}\n' "$H_V1" >"$rsi/releases/v1/feature-landings.json"
  if [ "$kind" = control ]; then
    cat >"$rsi/releases/v1/spawn-node-gateway" <<'EOF'
#!/usr/bin/env bash
echo "gateway:v1"
EOF
    chmod 0755 "$rsi/releases/v1/spawn-node-gateway"
    mkdir -p "$rsi/releases/v1/web/dist"
    printf '<html>v1</html>\n' >"$rsi/releases/v1/web/dist/index.html"
    printf '{"schema_version":1,"features":[]}\n' >"$rsi/releases/v1/feature-coverage.json"
    printf '{"schema_version":1,"initiative_id":"spawn","features":[]}\n' >"$rsi/releases/v1/registry.json"
  fi
  (
    cd "$rsi/releases/v1"
    find . -maxdepth 4 -type f ! -name SHA256SUMS | sed 's#^\./##' | LC_ALL=C sort | xargs sha256sum >SHA256SUMS
  )
  ln -sfn "releases/v1" "$rsi/current"
  ln -sfn "releases/v1" "$rsi/previous"
  ln -sfn "../current/spawn" "$rsi/bin/spawn"
  if [ "$kind" = control ]; then
    ln -sfn "../current/spawn-node-gateway" "$rsi/bin/spawn-node-gateway"
    ln -sfn "current/web/dist" "$rsi/web"
  fi
}

# build_gcp_fixture <root>: full fake gcp-edge host with a staged TAG control
# release (real self-upgrade symlink, mock controller, spawn.env token, bare
# missions repo anchored at 08838425 with the target object).
build_gcp_fixture() {
  local root=$1
  local gcp="$root/gcp-edge"
  local home="$gcp/home"
  local rsi="$home/.local/share/spawn-rsi"
  mkdir -p "$home/spawn/deploy" "$rsi/releases/$TAG" "$rsi/missions"
  seed_rsi_v1 "$rsi" control
  # Staged TAG control-plane release (the published x86 layout the conductor
  # expects under releases/<tag>).
  write_spawn_stub "$rsi/releases/$TAG/spawn" "$TAG"
  cat >"$rsi/releases/$TAG/spawn-node-gateway" <<EOF
#!/usr/bin/env bash
echo "gateway:$TAG"
EOF
  chmod 0755 "$rsi/releases/$TAG/spawn-node-gateway"
  mkdir -p "$rsi/releases/$TAG/web/dist/assets"
  printf '<html>%s</html>\n' "$TAG" >"$rsi/releases/$TAG/web/dist/index.html"
  printf 'console.log("%s");\n' "$TAG" >"$rsi/releases/$TAG/web/dist/assets/app.js"
  printf '{"schema_version":1,"head":"%s","cards":[{"id":"q"}]}\n' "$TARGET_FULL" >"$rsi/releases/$TAG/feature-landings.json"
  printf '{"schema_version":1,"snapshot_head":"%s","features":[]}\n' "$TARGET_FULL" >"$rsi/releases/$TAG/feature-coverage.json"
  printf '{"schema_version":1,"initiative_id":"spawn","boundary":{"project_name":"Spawn"},"features":[]}\n' >"$rsi/releases/$TAG/registry.json"
  (
    cd "$rsi/releases/$TAG"
    find . -maxdepth 4 -type f ! -name SHA256SUMS | sed 's#^\./##' | LC_ALL=C sort | xargs sha256sum >SHA256SUMS
  )
  # Token/env file the contract probe reads (token VALUE must stay secret).
  printf 'SPAWN_SERVE_TOKEN=%s\n' "$FLEET_TOKEN_CANARY" >"$rsi/spawn.env"
  chmod 0600 "$rsi/spawn.env"
  # The host checkout runs the REAL self-upgrade.sh; controller.sh is mocked.
  ln -sfn "$repo/deploy/self-upgrade.sh" "$home/spawn/deploy/self-upgrade.sh"
  write_controller_mock "$home/spawn/deploy"
  # Bare missions repo: main starts at the root anchor; target object fetched.
  local missions="$rsi/missions/spawn.git"
  git init --bare -q "$missions"
  git --git-dir="$missions" fetch -q "$repo" "$ANCHOR_FULL" "$TARGET_FULL"
  git --git-dir="$missions" update-ref refs/heads/main "$ANCHOR_FULL"
}

# build_orb_fixture <root>: fake orb host with a v1 predecessor only; the TAG
# worker release arrives via the artifact tarball the rollout extracts.
build_orb_fixture() {
  local root=$1
  local orb="$root/orb"
  local home="$orb/home"
  local rsi="$home/.local/share/spawn-rsi"
  mkdir -p "$home/spawn/deploy"
  seed_rsi_v1 "$rsi" worker
  ln -sfn "$repo/deploy/self-upgrade.sh" "$home/spawn/deploy/self-upgrade.sh"
}

# build_arm_artifacts <root>: deterministic fake aarch64 tarball +
# SHA256SUMS.aarch64 in <root>/artifacts.
build_arm_artifacts() {
  local root=$1
  local art="$root/artifacts" stage="$scratch/arm-stage"
  mkdir -p "$art" "$stage"
  write_spawn_stub "$stage/spawn" "$TAG"
  (
    cd "$stage"
    find . -maxdepth 2 -type f ! -name SHA256SUMS | sed 's#^\./##' | LC_ALL=C sort | xargs sha256sum >SHA256SUMS
  )
  tar -czf "$art/spawn-linux-aarch64.tar.gz" -C "$stage" .
  (
    cd "$art"
    sha256sum spawn-linux-aarch64.tar.gz >SHA256SUMS.aarch64
  )
}

run_fleet() {
  # run_fleet <root> <out> <err> [extra args...]
  local root=$1 out=$2 err=$3
  shift 3
  MOCK_FLEET_ROOT="$root" MOCK_BIN="$mock_bin" \
  SPAWN_DATABASE_URL="$FLEET_DSN_CANARY" \
    bash "$fleet_sh" "$TAG" --ssh "$mock_bin/ssh" \
    --artifact-dir "$root/artifacts" \
    --worker-settle-secs 0 --probe-retries 1 --probe-interval 0 \
    "$@" >"$out" 2>"$err"
}

# -----------------------------------------------------------------------------
# A. Argument validation
# -----------------------------------------------------------------------------
rc=0
bash "$fleet_sh" >"$scratch/a-noargs.out" 2>"$scratch/a-noargs.err" || rc=$?
check "(A) no tag exits 2 (got $rc)" [ "$rc" -eq 2 ]

for bad in "1.0.0-abcdef01" "v0.1-abcdef01" "v0.1.0-xyz" "v0.1.0-45ef9ea" "not-a-tag"; do
  rc=0
  bash "$fleet_sh" "$bad" >"$scratch/a-bad.out" 2>"$scratch/a-bad.err" || rc=$?
  check "(A) bad tag '$bad' exits 2 (got $rc)" [ "$rc" -eq 2 ]
done
rc=0
bash "$fleet_sh" "v0.1.0-deadbeef" extra-positional >"$scratch/a-extra.out" 2>"$scratch/a-extra.err" || rc=$?
check "(A) extra positional exits 2 (got $rc)" [ "$rc" -eq 2 ]
rc=0
bash "$fleet_sh" "$TAG" --no-such-flag >"$scratch/a-flag.out" 2>"$scratch/a-flag.err" || rc=$?
check "(A) unknown flag exits 2 (got $rc)" [ "$rc" -eq 2 ]
rc=0
bash "$fleet_sh" "$TAG" --nodes-expected abc >"$scratch/a-int.out" 2>"$scratch/a-int.err" || rc=$?
check "(A) non-numeric --nodes-expected exits 2 (got $rc)" [ "$rc" -eq 2 ]
rc=0
bash "$fleet_sh" "$TAG" --anchor "zzz" >"$scratch/a-anchor.out" 2>"$scratch/a-anchor.err" || rc=$?
check "(A) bad --anchor exits 2 (got $rc)" [ "$rc" -eq 2 ]

# -----------------------------------------------------------------------------
# B. --dry-run plan
# -----------------------------------------------------------------------------
dry_root="$scratch/root-dry"
mkdir -p "$dry_root"
rc=0
bash "$fleet_sh" "$TAG" --dry-run --ssh "$mock_bin/ssh" \
  --artifact-dir "$dry_root/artifacts" >"$scratch/b-dry.all" 2>&1 || rc=$?
check "(B) --dry-run exits 0 (got $rc)" [ "$rc" -eq 0 ]
check "(B) dry-run prints gcp control-plane command with contract gate" \
  bash -c 'grep -q "ssh gcp-edge" "$1" && grep -q "deploy/self-upgrade.sh" "$1" && grep -q -- "--role control-plane" "$1" && grep -q -- "--verify-feature-contract" "$1"' _ "$scratch/b-dry.all"
check "(B) dry-run prints orb worker command with aarch64 checksums" \
  bash -c 'grep -q "ssh orb" "$1" && grep -q -- "--role worker-node" "$1" && grep -q "spawn-linux-aarch64.tar.gz" "$1" && grep -q "SHA256SUMS.aarch64" "$1"' _ "$scratch/b-dry.all"
check "(B) dry-run prints commit-tree anchor procedure" \
  bash -c 'grep -q "git commit-tree" "$1" && grep -q "08838425" "$1" && grep -q "merge-base --is-ancestor" "$1"' _ "$scratch/b-dry.all"
check "(B) dry-run prints controller update/verify and mission moved" \
  bash -c 'grep -q "controller.sh\" update" "$1" && grep -q "controller.sh\" verify" "$1" && grep -q "mission moved" "$1"' _ "$scratch/b-dry.all"
check "(B) dry-run passes the installed spawn as SPAWN_BIN to controller.sh update" \
  bash -c 'grep -q "SPAWN_BIN=\"[^\"]*/bin/spawn\" bash \"[^\"]*/deploy/controller.sh\" update" "$1"' _ "$scratch/b-dry.all"
check "(B) dry-run orders phases gcp control-plane before orb before missions" \
  bash -c '
    g=$(grep -n "phase 1/4: gcp-edge" "$1" | head -1 | cut -d: -f1)
    o=$(grep -n "phase 2/4: orb" "$1" | head -1 | cut -d: -f1)
    m=$(grep -n "phase 3/4: gcp-edge missions" "$1" | head -1 | cut -d: -f1)
    [ -n "$g" ] && [ -n "$o" ] && [ -n "$m" ] && [ "$g" -lt "$o" ] && [ "$o" -lt "$m" ]' _ "$scratch/b-dry.all"
check "(B) dry-run never invokes the mock ssh (no ssh.log)" [ ! -e "$dry_root/ssh.log" ]
rc=0
bash "$fleet_sh" "v0.1.0-deadbeef" --dry-run --ssh "$mock_bin/ssh" \
  --artifact-dir "$dry_root/legacy-artifacts" >"$scratch/b-legacy.all" 2>&1 || rc=$?
check "(B) legacy v0.1.0-<8-hex> rollback tag still dry-runs (got $rc)" [ "$rc" -eq 0 ]

# -----------------------------------------------------------------------------
# C. Full happy hermetic rollout
# -----------------------------------------------------------------------------
happy_root="$scratch/root-happy"
mkdir -p "$happy_root"
build_gcp_fixture "$happy_root"
build_orb_fixture "$happy_root"
build_arm_artifacts "$happy_root"
: >"$happy_root/ssh.log"
rc=0
run_fleet "$happy_root" "$scratch/c-happy.out" "$scratch/c-happy.err" --skip-backup || rc=$?
check "(C) full fleet rollout exits 0 (got $rc)" [ "$rc" -eq 0 ]
if [ "$rc" -ne 0 ]; then
  echo "--- happy stderr ---" >&2
  cat "$scratch/c-happy.err" >&2 || true
  echo "--- happy stdout tail ---" >&2
  tail -40 "$scratch/c-happy.out" >&2 || true
fi

ssh_log="$happy_root/ssh.log"
check "(C) ssh log records gcp and orb hosts" \
  bash -c 'grep -q "^ssh:gcp-edge:" "$1" && grep -q "^ssh:orb:" "$1"' _ "$ssh_log"
check "(C) gcp control-plane command carries contract + token file + skip-backup" \
  bash -c 'grep "^ssh:gcp-edge:.*deploy/self-upgrade.sh" "$1" | grep -q -- "--role control-plane" &&
    grep "^ssh:gcp-edge:.*deploy/self-upgrade.sh" "$1" | grep -q -- "--verify-feature-contract" &&
    grep "^ssh:gcp-edge:.*deploy/self-upgrade.sh" "$1" | grep -q -- "--serve-token-file" &&
    grep "^ssh:gcp-edge:.*deploy/self-upgrade.sh" "$1" | grep -q -- "--skip-backup"' _ "$ssh_log"
check "(C) orb command verifies the aarch64 tarball checksum and runs worker" \
  bash -c 'grep "^ssh:orb:" "$1" | grep -q "sha256sum -c --strict SHA256SUMS.aarch64" &&
    grep "^ssh:orb:" "$1" | grep -q "spawn-linux-aarch64.tar.gz" &&
    grep "^ssh:orb:" "$1" | grep -q -- "--role worker-node"' _ "$ssh_log"
check "(C) ordering: gcp control-plane precedes orb worker" \
  bash -c '
    g=$(grep -n "^ssh:gcp-edge:.*--role control-plane" "$1" | head -1 | cut -d: -f1)
    o=$(grep -n "^ssh:orb:.*--role worker-node" "$1" | head -1 | cut -d: -f1)
    [ -n "$g" ] && [ -n "$o" ] && [ "$g" -lt "$o" ]' _ "$ssh_log"
check "(C) ordering: orb worker precedes missions commit-tree" \
  bash -c '
    o=$(grep -n "^ssh:orb:.*--role worker-node" "$1" | head -1 | cut -d: -f1)
    m=$(grep -n "^ssh:gcp-edge:.*git commit-tree" "$1" | head -1 | cut -d: -f1)
    [ -n "$o" ] && [ -n "$m" ] && [ "$o" -lt "$m" ]' _ "$ssh_log"
check "(C) ordering: commit-tree precedes controller update precedes verify precedes moved" \
  bash -c '
    m=$(grep -n "git commit-tree" "$1" | head -1 | cut -d: -f1)
    u=$(grep -n "controller.sh\" update" "$1" | head -1 | cut -d: -f1)
    v=$(grep -n "controller.sh\" verify" "$1" | head -1 | cut -d: -f1)
    mv=$(grep -n "mission moved" "$1" | head -1 | cut -d: -f1)
    [ -n "$m" ] && [ -n "$u" ] && [ -n "$v" ] && [ -n "$mv" ] &&
      [ "$m" -lt "$u" ] && [ "$u" -lt "$v" ] && [ "$v" -lt "$mv" ]' _ "$ssh_log"

gcp_rsi="$happy_root/gcp-edge/home/.local/share/spawn-rsi"
orb_rsi="$happy_root/orb/home/.local/share/spawn-rsi"
check "(C) gcp current -> releases/$TAG" [ "$(readlink "$gcp_rsi/current")" = "releases/$TAG" ]
check "(C) orb current -> releases/$TAG after tarball worker upgrade" [ "$(readlink "$orb_rsi/current")" = "releases/$TAG" ]
check "(C) orb extracted release has verified spawn + inner SHA256SUMS" \
  bash -c '[ -x "$1/releases/$2/spawn" ] && [ -f "$1/releases/$2/SHA256SUMS" ] && (cd "$1/releases/$2" && sha256sum -c --strict SHA256SUMS >/dev/null 2>&1)' _ "$orb_rsi" "$TAG"

missions="$gcp_rsi/missions/spawn.git"
check "(C) missions main preserves anchor 08838425 as ancestor and moved off the root" \
  bash -c '
    m=$1; anchor=$2; target=$3
    git --git-dir="$m" merge-base --is-ancestor "$anchor" refs/heads/main
    main=$(git --git-dir="$m" rev-parse refs/heads/main)
    [ "$main" != "$anchor" ]
    main_tree=$(git --git-dir="$m" rev-parse refs/heads/main^{tree})
    target_tree=$(git --git-dir="$m" rev-parse "$target^{tree}")
    [ "$main_tree" = "$target_tree" ]' \
  _ "$missions" "$ANCHOR_FULL" "$TARGET_FULL"
check "(C) missions FF used commit-tree with an empty target-tree diff (recorded output)" \
  grep -q "tree-diff=empty" "$scratch/c-happy.out"

gcp_events="$happy_root/gcp-edge/events.log"
check "(C) gcp ran controller update then verify" \
  bash -c 'grep -q "^controller:update spawn" "$1" && grep -q "controller-verify-ok:spawn" "$1"' _ "$gcp_events"
check "(C) gcp recorded spawn mission moved with from/to" \
  bash -c 'grep -E "^spawn:'"$TAG"':mission moved --source .*missions/spawn.git --from [0-9a-f]{40} --to [0-9a-f]{40}$" "$1"' _ "$gcp_events"
check "(C) gcp control-plane recorded deploy.finished for the TAG head" \
  grep -Fq "spawn:$TAG:mission deployed --head $TARGET_FULL" "$gcp_events"
check "(C) gcp contract curls hit both feature endpoints" \
  bash -c 'grep -qx "curl:http://127.0.0.1:8787/api/features" "$1" && grep -qx "curl:http://127.0.0.1:8787/api/features/truth" "$1"' _ "$gcp_events"
check "(C) final alignment printed tag equality and 5/5 nodes" \
  bash -c 'grep -q "ALIGNMENT tag=$2" "$1" && grep -q "nodes active=5/5" "$1" && grep -q "ROLLOUT ALIGNED" "$1"' _ "$scratch/c-happy.out" "$TAG"
check "(C) final truth purity check passed" grep -q "truth alignment ok: snapshot_head=${TARGET_FULL:0:12} purity.clean=true" "$scratch/c-happy.out"
check "(C) DSN and token canaries leak nowhere in output/ssh-log/events/argv" \
  bash -c '! grep -qE "CANARY_FLEET_DSN_PW|CANARY_FLEET_GCP_TOKEN" "$1" "$2" "$3" "$4" "$5" "$6"' \
    _ "$scratch/c-happy.out" "$scratch/c-happy.err" "$ssh_log" "$gcp_events" \
      "$happy_root/gcp-edge/curl-argv.log" "$happy_root/orb/events.log"
check "(C) gcp bearer token never reached curl argv" \
  bash -c '! grep -q "CANARY_FLEET_GCP_TOKEN" "$1"' _ "$happy_root/gcp-edge/curl-argv.log"

# -----------------------------------------------------------------------------
# D. gcp failure -> fail-closed abort; orb never contacted
# -----------------------------------------------------------------------------
abort_root="$scratch/root-abort"
mkdir -p "$abort_root/gcp-edge/home/spawn/deploy" "$abort_root/orb/home"
# gcp host whose self-upgrade is a forced-failing stub (orchestration failure).
cat >"$abort_root/gcp-edge/home/spawn/deploy/self-upgrade.sh" <<'EOF'
#!/usr/bin/env bash
echo "mock gcp self-upgrade forced failure" >&2
exit 1
EOF
chmod 0755 "$abort_root/gcp-edge/home/spawn/deploy/self-upgrade.sh"
# orb fixture exists and is valid-looking but must never be invoked.
build_orb_fixture "$abort_root"
build_arm_artifacts "$abort_root"
: >"$abort_root/ssh.log"
rc=0
run_fleet "$abort_root" "$scratch/d-abort.out" "$scratch/d-abort.err" || rc=$?
check "(D) gcp failure aborts fleet with nonzero (got $rc)" [ "$rc" -ne 0 ]
check "(D) abort message names gcp and says orb untouched" \
  bash -c 'grep -q "gcp-edge control-plane rollout to .* failed" "$1" && grep -q "orb .* untouched" "$1"' _ "$scratch/d-abort.err"
check "(D) ssh log has the failed gcp call" grep -q "^ssh:gcp-edge:.*deploy/self-upgrade.sh" "$abort_root/ssh.log"
check "(D) orb is NEVER contacted after gcp failure" \
  bash -c '! grep -q "^ssh:orb:" "$1"' _ "$abort_root/ssh.log"
check "(D) no orb worker events were produced" [ ! -s "$abort_root/orb/events.log" ]

# -----------------------------------------------------------------------------
# E. Missions anchor not an ancestor -> commit-tree check fails closed before
#    the controller steps.
# -----------------------------------------------------------------------------
bad_root="$scratch/root-badanchor"
mkdir -p "$bad_root"
build_gcp_fixture "$bad_root"
build_orb_fixture "$bad_root"
build_arm_artifacts "$bad_root"
# Replace the gcp bare missions repo with one rooted at an unrelated commit
# (no 08838425 ancestry). The snippet fetches the named objects from the repo
# source, but the ancestor gate must still reject the graft.
bad_src="$scratch/bad-missions-src"
mkdir -p "$bad_src"
git -C "$bad_src" init -q
git -C "$bad_src" config user.email test@example.com
git -C "$bad_src" config user.name test
printf 'unrelated\n' >"$bad_src/README.md"
git -C "$bad_src" add README.md
git -C "$bad_src" commit -qm "unrelated root"
bad_missions="$bad_root/gcp-edge/home/.local/share/spawn-rsi/missions/spawn.git"
python3 -I - "$bad_missions" <<'PY'
import shutil, sys
shutil.rmtree(sys.argv[1], ignore_errors=True)
PY
git init --bare -q "$bad_missions"
git --git-dir="$bad_missions" fetch -q "$bad_src" HEAD
git --git-dir="$bad_missions" update-ref refs/heads/main FETCH_HEAD
# The anchor object exists (fetched by full SHA) but is NOT on main's history,
# so the snippet's ancestor gate is the authority that must reject the graft.
git --git-dir="$bad_missions" fetch -q "$repo" "$ANCHOR_FULL"
: >"$bad_root/ssh.log"
rc=0
MOCK_FLEET_ROOT="$bad_root" MOCK_BIN="$mock_bin" \
SPAWN_DATABASE_URL="$FLEET_DSN_CANARY" \
  bash "$fleet_sh" "$TAG" --ssh "$mock_bin/ssh" \
  --artifact-dir "$bad_root/artifacts" \
  --missions-source "$repo" \
  --worker-settle-secs 0 --probe-retries 1 --probe-interval 0 \
  >"$scratch/e-bad.out" 2>"$scratch/e-bad.err" || rc=$?
check "(E) missing anchor ancestry fails the rollout nonzero (got $rc)" [ "$rc" -ne 0 ]
check "(E) remote ancestor violation is reported" grep -q "NOT an ancestor" "$scratch/e-bad.err"
check "(E) missions commit-tree was attempted" grep -q "git commit-tree" "$bad_root/ssh.log"
check "(E) controller update never runs after the missions failure" \
  bash -c '! grep -q "controller.sh\" update" "$1"' _ "$bad_root/ssh.log"
check "(E) mission moved never runs after the missions failure" \
  bash -c '! grep -q "mission moved" "$1"' _ "$bad_root/ssh.log"
check "(E) bad missions main was not rewritten to the release commit" \
  bash -c 'm=$(git --git-dir="$1" rev-parse refs/heads/main); [ "$m" != "$2" ] && ! git --git-dir="$1" merge-base --is-ancestor "$3" refs/heads/main 2>/dev/null' \
    _ "$bad_missions" "$TARGET_FULL" "$ANCHOR_FULL"

echo "test-fleet-rollout: $passed passed, $failures failed"
[ "$failures" -eq 0 ]
