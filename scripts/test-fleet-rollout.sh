#!/usr/bin/env bash
# Hermetic mock-SSH / fake-host contract suite for scripts/fleet-rollout.sh.
# shellcheck disable=SC2016
set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
fleet_sh=$repo/scripts/fleet-rollout.sh
# shellcheck source=deploy/test-common.sh disable=SC1091
. "$repo/deploy/test-common.sh"

scratch=$(mktemp -d "${TMPDIR:-/tmp}/fleet-rollout-test.XXXXXX")
if [ -n "${FLEET_TEST_KEEP_SCRATCH:-}" ]; then echo "FLEET_TEST_SCRATCH=$scratch"
else trap 'rm_tree "$scratch"' EXIT; fi

mock_bin=$scratch/mocks; mkdir -p "$mock_bin"
TARGET_FULL=$(git -C "$repo" rev-parse HEAD)
ANCHOR_FULL=$(git -C "$repo" rev-parse 08838425)
TAG="v0.1.1458-${TARGET_FULL:0:8}"
H_V1=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
FLEET_DSN_CANARY='postgres://fleetowner:CANARY_FLEET_DSN_PW@db.fleet.internal:5432/spawn'
FLEET_TOKEN_CANARY='CANARY_FLEET_GCP_TOKEN_9f8e7d6c'

# Mock systemctl, curl, ssh
mk_exec "$mock_bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
sd=${MOCK_SYSCTL_STATE:?}; log=${MOCK_EVENTS_LOG:?}; mkdir -p "$sd"
while [ "$#" -gt 0 ]; do case "$1" in --user|--job-mode=*) shift ;; --job-mode) shift 2 ;; *) break ;; esac; done
cmd=${1-}; shift || true
norm() { case $1 in *.service|*.socket|*.path|*.timer|*.target) printf '%s\n' "$1" ;; *) printf '%s.service\n' "$1" ;; esac; }
st() { [ -f "$sd/activestate.$1" ] && cat "$sd/activestate.$1" || { [ -f "$sd/active.$1" ] && cat "$sd/active.$1" || echo active; }; }
case "$cmd" in
  show)
    prop="" u=""
    while [ "$#" -gt 0 ]; do case "$1" in -p) prop=$2; shift 2 ;; --value) shift ;; *) u=$(norm "$1"); shift ;; esac; done
    [ ! -f "$sd/fail_show.$u" ] || exit 1
    case "$prop" in
      ActiveState) st "$u" ;;
      SubState) [ -f "$sd/substate.$u" ] && cat "$sd/substate.$u" || echo running ;;
      Result) [ -f "$sd/result.$u" ] && cat "$sd/result.$u" || echo success ;;
      NRestarts) [ -f "$sd/nrestarts.$u" ] && cat "$sd/nrestarts.$u" || echo 0 ;;
      LoadState) [ -f "$sd/loadstate.$u" ] && cat "$sd/loadstate.$u" || { [[ "$u" == *.socket || "$u" == *.path ]] && echo not-found || echo loaded; } ;;
      ExecStartPre) [ -f "$sd/execstartpre.$u" ] && cat "$sd/execstartpre.$u" || echo "" ;;
      *) echo "" ;;
    esac ;;
  is-active) [ "${1-}" = --quiet ] && shift || true; [ "$(st "$(norm "${1-}")")" = active ] ;;
  restart|start)
    u=""; while [ "$#" -gt 0 ]; do case "$1" in --job-mode=*) shift ;; --job-mode) shift 2 ;; *) u=$(norm "$1"); shift ;; esac; done
    printf 'systemctl:%s:%s\n' "$cmd" "$u" >>"$log"; [ ! -f "$sd/fail_restart.$u" ] || exit 1
    echo active >"$sd/active.$u"; echo active >"$sd/activestate.$u"; echo running >"$sd/substate.$u"; echo success >"$sd/result.$u"; echo 0 >"$sd/nrestarts.$u"
    [ -n "${MOCK_RSI_DIR-}" ] && [ -L "$MOCK_RSI_DIR/current" ] && readlink -- "$MOCK_RSI_DIR/current" >"$sd/unitver.$u" || true ;;
  stop)
    us=(); for x in "$@"; do us+=("$(norm "$x")"); done; printf 'systemctl:stop:%s\n' "${us[*]}" >>"$log"
    for u in "${us[@]}"; do [ ! -f "$sd/fail_stop.$u" ] || exit 1; echo inactive >"$sd/active.$u"; echo inactive >"$sd/activestate.$u"; echo dead >"$sd/substate.$u"; echo success >"$sd/result.$u"; done ;;
  *) printf 'systemctl:%s:%s\n' "$cmd" "$*" >>"$log" ;;
esac
EOF

mk_exec "$mock_bin/curl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
sd=${MOCK_SYSCTL_STATE:?}; log=${MOCK_EVENTS_LOG:?}; alog=${MOCK_CURL_ARGV_LOG:-}
url="" out="" prev=""
for a in "$@"; do url=$a; done
[ -n "$alog" ] && printf '%s\n' "$*" >>"$alog"
for a in "$@"; do
  if [ "$prev" = -o ] || [ "$prev" = --output ]; then out=$a; prev=""; continue; fi
  case "$a" in -o|--output) prev=$a ;; -o*) out=${a#-o} ;; esac
done
printf 'curl:%s\n' "$url" >>"$log"
head=0000000000000000000000000000000000000000
if [ -n "${MOCK_RSI_DIR:-}" ] && [ -f "$sd/unitver.spawn-serve.service" ]; then
  tag=$(basename "$(cat "$sd/unitver.spawn-serve.service")" 2>/dev/null || true)
  lf="$MOCK_RSI_DIR/releases/$tag/feature-landings.json"
  if [ -n "$tag" ] && [ -f "$lf" ]; then h=$(jq -r '.head // empty' "$lf" 2>/dev/null || true); [[ "$h" =~ ^[0-9a-f]{40}$ ]] && head=$h; fi
fi
code=200 body=""
case "$url" in
  *"/api/features/truth"*) body=$(jq -cn --arg h "$head" '{schema_version:1,snapshot_head:$h,registry_sha256:"00",purity:{schema_version:1,clean:true,counts:{},findings:[]}}') ;;
  *"/api/features"*) body=$(jq -cn --arg h "$head" '{generated_at_ms:1,live_anchor:{head:$h,ok:true},main_landings:{state:"read",path:"/mock/feature-landings.json",head:$h,cards:12},missions:[]}') ;;
  *"/api/home"*)
    calls=0
    [ -f "$sd/home_calls" ] && calls=$(cat "$sd/home_calls")
    calls=$((calls + 1))
    printf '%s\n' "$calls" >"$sd/home_calls"
    if [ -f "$sd/home_body.$calls" ]; then
      body=$(cat "$sd/home_body.$calls")
    elif [ -f "$sd/home_body" ]; then
      body=$(cat "$sd/home_body")
    else
      body='{"system_status":{"tone":"healthy","reasons":[],"host_resources":{"disk":{"label":"root","low":false,"available_bytes":38654705664,"total_bytes":52613349376}}},"always_on":{"running":4,"expected":4}}'
    fi
    ;;
  *"/api/agents"*)
    [ -f "$sd/agents_code" ] && code=$(cat "$sd/agents_code")
    if [ -f "$sd/agents_body" ]; then
      body=$(cat "$sd/agents_body")
    else
      body='{"agents":[],"count":0}'
    fi
    ;;
  *":18096"*) code=404 ;;
esac
[ -n "$out" ] && printf '%s' "$body" >"$out" || { [ -n "$body" ] && printf '%s' "$body"; }
printf '%s' "$code"
EOF

mk_exec "$mock_bin/ssh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
root=${MOCK_FLEET_ROOT:?}; mock_bin=${MOCK_BIN:?}; host="" cmd="" args=("$@"); i=0
while [ "$i" -lt "${#args[@]}" ]; do
  a=${args[$i]}
  case "$a" in -o) i=$((i + 1)) ;; -*) ;; *) [ -z "$host" ] && host=$a || cmd=$a ;; esac
  i=$((i + 1))
done
[ -n "$host" ] || { echo "mock-ssh: no host" >&2; exit 2; }
hroot="$root/$host"; mkdir -p "$hroot/home" "$hroot/sysctl-state"
printf 'ssh:%s:%s\n' "$host" "${cmd//$'\n'/|}" >>"$root/ssh.log"
export HOME="$hroot/home" MOCK_SYSCTL_STATE="$hroot/sysctl-state" MOCK_EVENTS_LOG="$hroot/events.log" \
       MOCK_CURL_ARGV_LOG="$hroot/curl-argv.log" MOCK_RSI_DIR="$hroot/home/.local/share/spawn-rsi" PATH="$mock_bin:$hroot/bin:$PATH"
[ -n "$cmd" ] && exec bash -c "$cmd"
EOF

REAL_SPAWN_BIN="${SPAWN_BIN:-}"
if [ -z "$REAL_SPAWN_BIN" ]; then
  for _cand in "${CARGO_TARGET_DIR:-}/debug/spawn" "$repo/target/debug/spawn"; do
    if [ -n "$_cand" ] && [ -x "$_cand" ]; then REAL_SPAWN_BIN=$_cand; break; fi
  done
fi

# Fixture builders
write_spawn_stub() {
  mk_exec "$1" <<EOF
#!/usr/bin/env bash
set -euo pipefail
if [ "\${1-}" = ops ] && [ "\${2-}" = upgrade ]; then
  if [ -n "${REAL_SPAWN_BIN}" ] && [ -x "${REAL_SPAWN_BIN}" ]; then
    exec "${REAL_SPAWN_BIN}" "\$@"
  fi
  rsi="\${MOCK_RSI_DIR:-\$HOME/.local/share/spawn-rsi}" role="" ver=""
  shift 2
  while [ "\$#" -gt 0 ]; do
    case "\$1" in
      --rsi-dir) rsi=\$2; shift 2 ;;
      --role) role=\$2; shift 2 ;;
      --version) ver=\$2; shift 2 ;;
      --serve-token-file|--probe-retries|--probe-interval|--worker-settle-secs) shift 2 ;;
      *) shift ;;
    esac
  done
  ln -sfn "releases/\$ver" "\$rsi/current"
  : >>"\${MOCK_EVENTS_LOG:?}"
  if [ "\$role" = control-plane ]; then
    systemctl --user restart spawn-serve.service
    curl -sS -o /dev/null http://127.0.0.1:8787/api/features >/dev/null
    curl -sS -o /dev/null http://127.0.0.1:8787/api/features/truth >/dev/null
    head=\$(jq -r '.head // empty' "\$rsi/releases/\$ver/feature-landings.json")
    echo "spawn:\$ver:mission deployed --head \$head --ok true --by owner --reason self-upgrade \$ver" >>"\${MOCK_EVENTS_LOG:?}"
  fi
  exit 0
fi
echo "spawn:$2:\$*" >>"\${MOCK_EVENTS_LOG:?}"
[ "\${1-}" = node ] && [ "\${2-}" = list ] && [ "\${3-}" = --json ] && printf '[{"name":"gcp-edge","status":"active","state":"active"},{"name":"orb-1","status":"active","state":"active"},{"name":"orb-2","status":"active","state":"active"},{"name":"n199","status":"active","state":"active"},{"name":"mac24","status":"active","state":"active"}]\n'
exit 0
EOF
}

write_sums() {
  local tmp
  tmp=$(mktemp "${TMPDIR:-/tmp}/fleet-sums.XXXXXX")
  (cd "$1" && find . -maxdepth 4 -type f ! -name SHA256SUMS | sed 's#^\./##' | LC_ALL=C sort | xargs sha256sum >"$tmp")
  mv -f "$tmp" "$1/SHA256SUMS"
}

seed_v1() {
  local rsi=$1 kind=$2
  mkdir -p "$rsi/releases/v1" "$rsi/bin"
  write_spawn_stub "$rsi/releases/v1/spawn" v1
  printf '{"schema_version":1,"head":"%s","cards":[]}\n' "$H_V1" >"$rsi/releases/v1/feature-landings.json"
  if [ "$kind" = control ]; then
    mk_exec "$rsi/releases/v1/spawn-node-gateway" <<<$'#!/usr/bin/env bash\necho gateway:v1'
    mkdir -p "$rsi/releases/v1/web/dist"
    printf '<html>v1</html>\n' >"$rsi/releases/v1/web/dist/index.html"
    printf '{"schema_version":1,"features":[]}\n' >"$rsi/releases/v1/feature-coverage.json"
    printf '{"schema_version":1,"initiative_id":"spawn","features":[]}\n' >"$rsi/releases/v1/registry.json"
  fi
  write_sums "$rsi/releases/v1"
  ln -sfn releases/v1 "$rsi/current"; ln -sfn releases/v1 "$rsi/previous"; ln -sfn ../current/spawn "$rsi/bin/spawn"
  if [ "$kind" = control ]; then ln -sfn ../current/spawn-node-gateway "$rsi/bin/spawn-node-gateway"; ln -sfn current/web/dist "$rsi/web"; fi
}

build_gcp() {
  local home="$1/gcp-edge/home" rsi="$1/gcp-edge/home/.local/share/spawn-rsi"
  mkdir -p "$home/spawn/deploy" "$rsi/releases/$TAG/web/dist/assets" "$rsi/missions"
  seed_v1 "$rsi" control
  write_spawn_stub "$rsi/releases/$TAG/spawn" "$TAG"
  mk_exec "$rsi/releases/$TAG/spawn-node-gateway" <<<$'#!/usr/bin/env bash\necho gateway:'"$TAG"
  printf '<html>%s</html>\n' "$TAG" >"$rsi/releases/$TAG/web/dist/index.html"
  printf 'console.log("%s");\n' "$TAG" >"$rsi/releases/$TAG/web/dist/assets/app.js"
  printf '{"schema_version":1,"head":"%s","cards":[{"id":"q"}]}\n' "$TARGET_FULL" >"$rsi/releases/$TAG/feature-landings.json"
  printf '{"schema_version":1,"snapshot_head":"%s","features":[]}\n' "$TARGET_FULL" >"$rsi/releases/$TAG/feature-coverage.json"
  printf '{"schema_version":1,"initiative_id":"spawn","boundary":{"project_name":"Spawn"},"features":[]}\n' >"$rsi/releases/$TAG/registry.json"
  write_sums "$rsi/releases/$TAG"
  printf 'SPAWN_SERVE_TOKEN=%s\n' "$FLEET_TOKEN_CANARY" >"$rsi/spawn.env"; chmod 0600 "$rsi/spawn.env"
  mk_exec "$home/spawn/deploy/controller.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "controller:$*" >>"${MOCK_EVENTS_LOG:?}"
case "${1-}" in
  update) live=${SPAWN_LIVE:-$HOME/.local/share/spawn-rsi}; mkdir -p "$live/controllers"; ln -sfn "spawn-${4-}" "$live/controllers/${2-}" 2>/dev/null || true ;;
  verify) echo "controller-verify-ok:${2-}" >>"${MOCK_EVENTS_LOG:?}" ;;
esac
EOF
  git init --bare -q "$rsi/missions/spawn.git"
  git --git-dir="$rsi/missions/spawn.git" fetch -q "$repo" "$ANCHOR_FULL" "$TARGET_FULL"
  git --git-dir="$rsi/missions/spawn.git" update-ref refs/heads/main "$ANCHOR_FULL"
}

build_orb_and_arm() {
  local root=$1 home="$1/orb/home" art="$1/artifacts" stage="$scratch/arm-stage"
  mkdir -p "$home/spawn/deploy" "$art" "$stage"
  seed_v1 "$home/.local/share/spawn-rsi" worker
  write_spawn_stub "$stage/spawn" "$TAG"; write_sums "$stage"
  tar -czf "$art/spawn-linux-aarch64.tar.gz" -C "$stage" .
  (cd "$art" && sha256sum spawn-linux-aarch64.tar.gz >SHA256SUMS.aarch64)
}

run_fleet() {
  local root=$1 out=$2 err=$3; shift 3
  MOCK_FLEET_ROOT="$root" MOCK_BIN="$mock_bin" SPAWN_DATABASE_URL="$FLEET_DSN_CANARY" \
    bash "$fleet_sh" "$TAG" --ssh "$mock_bin/ssh" --artifact-dir "$root/artifacts" \
    --worker-settle-secs 0 --probe-retries 1 --probe-interval 0 "$@" >"$out" 2>"$err"
}

# A. Argument validation (exit 2)
for args in "" "1.0.0-abcdef01" "v0.1-abcdef01" "v0.1.0-xyz" "v0.1.0-45ef9ea" "not-a-tag" \
            "v0.1.0-deadbeef extra" "$TAG --no-such-flag" "$TAG --nodes-expected abc" "$TAG --home-timeout-secs abc" "$TAG --anchor zzz"; do
  rc=0
  # shellcheck disable=SC2086
  bash "$fleet_sh" $args >/dev/null 2>&1 || rc=$?
  check "(A) rejects '$args' (rc=$rc)" [ "$rc" -eq 2 ]
done

# A2. Loopback URL spoofing (userinfo before @, host suffix) is rejected
for bad in \
  "http://127.0.0.1:80@evil.example/api/features/truth" \
  "http://localhost:@evil.example/api/features/truth" \
  "http://[::1]@evil.example/api/features/truth" \
  "http://127.0.0.1.evil.example/api/features/truth"; do
  rc=0
  bash "$fleet_sh" "$TAG" --dry-run --ssh "$mock_bin/ssh" --truth-url "$bad" >/dev/null 2>&1 || rc=$?
  check "(A2) rejects spoofed loopback truth-url '$bad' (rc=$rc)" [ "$rc" -eq 2 ]
done
rc=0
bash "$fleet_sh" "$TAG" --dry-run --ssh "$mock_bin/ssh" --home-url "http://localhost:@evil.example/api/home" >/dev/null 2>&1 || rc=$?
check "(A2) rejects spoofed loopback home-url (rc=$rc)" [ "$rc" -eq 2 ]

# B. --dry-run plan ordering & zero ssh invocations
dry_root="$scratch/root-dry"; mkdir -p "$dry_root"
rc=0; bash "$fleet_sh" "$TAG" --dry-run --ssh "$mock_bin/ssh" --artifact-dir "$dry_root/artifacts" >"$scratch/b.all" 2>&1 || rc=$?
check "(B) --dry-run ok & never invokes ssh" [ "$rc" -eq 0 ] && [ ! -e "$dry_root/ssh.log" ]
check "(B) dry-run prints gcp/orb/missions/controller/SPAWN_BIN in order" bash -c '
  grep -q "ssh gcp-edge" "$1" && grep -q -- "--role control-plane" "$1" && grep -q -- "--verify-feature-contract" "$1" \
  && grep -q "ssh orb" "$1" && grep -q -- "--role worker-node" "$1" && grep -q "SHA256SUMS.aarch64" "$1" \
  && grep -q "git commit-tree" "$1" && grep -q "08838425" "$1" && grep -q "merge-base --is-ancestor" "$1" \
  && grep -q "SPAWN_BIN=\"[^\"]*/bin/spawn\" bash \"[^\"]*/deploy/controller.sh\" update" "$1" \
  && grep -q "controller.sh\" verify" "$1" && grep -q "mission moved" "$1" \
  && g=$(grep -n "phase 1/4: gcp-edge" "$1" | head -1 | cut -d: -f1) \
  && o=$(grep -n "phase 2/4: orb" "$1" | head -1 | cut -d: -f1) \
  && m=$(grep -n "phase 3/4: gcp-edge missions" "$1" | head -1 | cut -d: -f1) \
  && [ "$g" -lt "$o" ] && [ "$o" -lt "$m" ]
' _ "$scratch/b.all"
rc=0; bash "$fleet_sh" "v0.1.0-deadbeef" --dry-run --ssh "$mock_bin/ssh" --artifact-dir "$dry_root/leg" >/dev/null 2>&1 || rc=$?
check "(B) legacy v0.1.0-deadbeef tag dry-runs" [ "$rc" -eq 0 ]

# C. Full happy hermetic rollout
happy="$scratch/root-happy"; mkdir -p "$happy"; build_gcp "$happy"; build_orb_and_arm "$happy"; : >"$happy/ssh.log"
rc=0; run_fleet "$happy" "$scratch/c.out" "$scratch/c.err" --skip-backup || rc=$?
check "(C) full rollout exits 0 (rc=$rc)" [ "$rc" -eq 0 ]
ssh_log="$happy/ssh.log"; gcp_rsi="$happy/gcp-edge/home/.local/share/spawn-rsi"; orb_rsi="$happy/orb/home/.local/share/spawn-rsi"; ev="$happy/gcp-edge/events.log"
check "(C) ssh ordering: gcp -> orb -> commit-tree -> controller update -> verify -> moved" bash -c '
  g=$(grep -n "^ssh:gcp-edge:.*--role control-plane" "$1" | head -1 | cut -d: -f1)
  o=$(grep -n "^ssh:orb:.*--role worker-node" "$1" | head -1 | cut -d: -f1)
  m=$(grep -n "git commit-tree" "$1" | head -1 | cut -d: -f1)
  u=$(grep -n "controller.sh\" update" "$1" | head -1 | cut -d: -f1)
  v=$(grep -n "controller.sh\" verify" "$1" | head -1 | cut -d: -f1)
  mv=$(grep -n "mission moved" "$1" | head -1 | cut -d: -f1)
  [ "$g" -lt "$o" ] && [ "$o" -lt "$m" ] && [ "$m" -lt "$u" ] && [ "$u" -lt "$v" ] && [ "$v" -lt "$mv" ] \
  && grep "^ssh:gcp-edge:.*ops upgrade" "$1" | grep -q -- "--verify-feature-contract" \
  && grep "^ssh:gcp-edge:.*ops upgrade" "$1" | grep -q -- "--serve-token-file" \
  && grep "^ssh:gcp-edge:.*ops upgrade" "$1" | grep -q -- "--skip-backup" \
  && grep "^ssh:orb:" "$1" | grep -q "sha256sum -c --strict SHA256SUMS.aarch64"
' _ "$ssh_log"
check "(C) gcp & orb current -> releases/$TAG with verified orb SHA256SUMS" bash -c '
  [ "$(readlink "$1/current")" = "releases/$3" ] && [ "$(readlink "$2/current")" = "releases/$3" ] \
  && (cd "$2/releases/$3" && sha256sum -c --strict SHA256SUMS >/dev/null 2>&1)
' _ "$gcp_rsi" "$orb_rsi" "$TAG"
check "(C) missions preserves anchor & matches target tree" bash -c '
  git --git-dir="$1" merge-base --is-ancestor "$2" refs/heads/main \
  && [ "$(git --git-dir="$1" rev-parse refs/heads/main)" != "$2" ] \
  && [ "$(git --git-dir="$1" rev-parse refs/heads/main^{tree})" = "$(git --git-dir="$1" rev-parse "$3^{tree}")" ] \
  && grep -q "tree-diff=empty" "$4"
' _ "$gcp_rsi/missions/spawn.git" "$ANCHOR_FULL" "$TARGET_FULL" "$scratch/c.out"
check "(C) events, curls, alignment, truth purity & zero secret leaks" bash -c '
  grep -q "^controller:update spawn" "$1" && grep -q "controller-verify-ok:spawn" "$1" \
  && grep -Eq "^spawn:$2:mission moved --source .*missions/spawn.git --from [0-9a-f]{40} --to [0-9a-f]{40}$" "$1" \
  && grep -Fq "spawn:$2:mission deployed --head $3" "$1" \
  && grep -qx "curl:http://127.0.0.1:8787/api/features" "$1" && grep -qx "curl:http://127.0.0.1:8787/api/features/truth" "$1" \
  && grep -qx "curl:http://127.0.0.1:8787/api/home" "$1" && grep -qx "curl:http://127.0.0.1:8787/api/agents" "$1" \
  && grep -q "ALIGNMENT tag=$2" "$4" && grep -q "nodes active=5/5" "$4" && grep -q "ROLLOUT ALIGNED" "$4" \
  && grep -Eq "ALIGNMENT home tone=healthy recovery=[0-9]+s always_on=4/4 disk=root" "$4" \
  && grep -q "truth alignment ok: snapshot_head=${3:0:12} purity.clean=true" "$4" \
  && ! grep -qE "CANARY_FLEET_DSN_PW|CANARY_FLEET_GCP_TOKEN" "$4" "$5" "$6" "$1" "$7" "$8"
' _ "$ev" "$TAG" "$TARGET_FULL" "$scratch/c.out" "$scratch/c.err" "$ssh_log" "$happy/gcp-edge/curl-argv.log" "$happy/orb/events.log"

check "(C) loopback alignment curl uses --noproxy '*' and no token in argv" bash -c '
  grep -Fq -- "--noproxy *" "$1" && ! grep -q "Authorization" "$1"
' _ "$happy/gcp-edge/curl-argv.log"

# D. gcp failure aborts fail-closed; orb never contacted
abort="$scratch/root-abort"; mkdir -p "$abort/gcp-edge/home/.local/share/spawn-rsi/releases/$TAG"
mk_exec "$abort/gcp-edge/home/.local/share/spawn-rsi/releases/$TAG/spawn" <<<$'#!/usr/bin/env bash\necho forced-fail >&2; exit 1'
build_orb_and_arm "$abort"; : >"$abort/ssh.log"
rc=0; run_fleet "$abort" "$scratch/d.out" "$scratch/d.err" || rc=$?
check "(D) gcp failure aborts and never touches orb" bash -c '
  [ "$1" -ne 0 ] && grep -q "gcp-edge control-plane rollout to .* failed" "$2" && grep -q "orb .* untouched" "$2" \
  && grep -q "^ssh:gcp-edge:.*ops upgrade" "$3" && ! grep -q "^ssh:orb:" "$3" && [ ! -s "$4" ]
' _ "$rc" "$scratch/d.err" "$abort/ssh.log" "$abort/orb/events.log"

# E. Missing anchor ancestry fails closed before controller steps
bad="$scratch/root-badanchor"; mkdir -p "$bad"; build_gcp "$bad"; build_orb_and_arm "$bad"
bsrc="$scratch/bad-src"; mkdir -p "$bsrc"
(cd "$bsrc" && git init -q && git config user.email t@t && git config user.name t && echo x >README.md && git add . && git commit -qm root)
bmis="$bad/gcp-edge/home/.local/share/spawn-rsi/missions/spawn.git"
rm_tree "$bmis"; git init --bare -q "$bmis"
git --git-dir="$bmis" fetch -q "$bsrc" HEAD && git --git-dir="$bmis" update-ref refs/heads/main FETCH_HEAD
git --git-dir="$bmis" fetch -q "$repo" "$ANCHOR_FULL"
: >"$bad/ssh.log"
rc=0; run_fleet "$bad" "$scratch/e.out" "$scratch/e.err" --missions-source "$repo" || rc=$?
check "(E) missing anchor fails closed before controller/moved & leaves main untouched" bash -c '
  [ "$1" -ne 0 ] && grep -q "NOT an ancestor" "$2" && grep -q "git commit-tree" "$3" \
  && ! grep -q "controller.sh\" update" "$3" && ! grep -q "mission moved" "$3" \
  && [ "$(git --git-dir="$4" rev-parse refs/heads/main)" != "$5" ]
' _ "$rc" "$scratch/e.err" "$bad/ssh.log" "$bmis" "$TARGET_FULL"

# F. Transient degraded /api/home on attempt 1 converges to healthy on attempt 2
conv="$scratch/root-conv"; mkdir -p "$conv/gcp-edge/sysctl-state"; build_gcp "$conv"; build_orb_and_arm "$conv"
printf '%s\n' '{"system_status":{"tone":"degraded","reasons":["supervisor_restarting"],"host_resources":{"disk":{"label":"root","low":false}}},"always_on":{"running":3,"expected":4}}' >"$conv/gcp-edge/sysctl-state/home_body.1"
rc=0; run_fleet "$conv" "$scratch/f.out" "$scratch/f.err" --skip-backup --home-timeout-secs 6 || rc=$?
check "(F) transient degraded /api/home converges and passes" bash -c '
  [ "$1" -eq 0 ] && grep -Eq "ALIGNMENT home tone=healthy recovery=[0-9]+s always_on=4/4 disk=root" "$2" \
  && [ "$(cat "$3")" = "2" ] && grep -q "ROLLOUT ALIGNED" "$2"
' _ "$rc" "$scratch/f.out" "$conv/gcp-edge/sysctl-state/home_calls"

# G. Persistent degraded /api/home fails closed with diagnostics
deg="$scratch/root-deg"; mkdir -p "$deg/gcp-edge/sysctl-state"; build_gcp "$deg"; build_orb_and_arm "$deg"
printf '%s\n' '{"system_status":{"tone":"degraded","reasons":["supervisor_down"],"host_resources":{"disk":{"label":"root","low":false}}},"always_on":{"running":3,"expected":4}}' >"$deg/gcp-edge/sysctl-state/home_body"
rc=0; run_fleet "$deg" "$scratch/g.out" "$scratch/g.err" --skip-backup --home-timeout-secs 1 || rc=$?
check "(G) persistent degraded /api/home fails closed" bash -c '
  [ "$1" -ne 0 ] && grep -q "home alignment failed" "$2" && grep -q "tone=degraded" "$2" \
  && grep -q "supervisor_down" "$2" && grep -q "always_on=3/4" "$2"
' _ "$rc" "$scratch/g.err"

# H. Healthy tmpdir disk misreport fails closed
tmpd="$scratch/root-tmpdir"; mkdir -p "$tmpd/gcp-edge/sysctl-state"; build_gcp "$tmpd"; build_orb_and_arm "$tmpd"
printf '%s\n' '{"system_status":{"tone":"healthy","reasons":[],"host_resources":{"disk":{"label":"tmpdir","low":false,"available_bytes":1000000,"total_bytes":2000000}}},"always_on":{"running":4,"expected":4}}' >"$tmpd/gcp-edge/sysctl-state/home_body"
rc=0; run_fleet "$tmpd" "$scratch/h.out" "$scratch/h.err" --skip-backup --home-timeout-secs 1 || rc=$?
check "(H) healthy tmpdir disk misreport fails closed" bash -c '
  [ "$1" -ne 0 ] && grep -q "home alignment failed" "$2" && grep -q "disk=tmpdir(low=false)" "$2"
' _ "$rc" "$scratch/h.err"

# I. Unsafe serve token fails closed before writing curl auth config
unsafe="$scratch/root-unsafe"; mkdir -p "$unsafe"; build_gcp "$unsafe"; build_orb_and_arm "$unsafe"
printf 'SPAWN_SERVE_TOKEN=CANARY_UNSAFE"TOKEN_9f8e\n' >"$unsafe/gcp-edge/home/.local/share/spawn-rsi/spawn.env"
chmod 0600 "$unsafe/gcp-edge/home/.local/share/spawn-rsi/spawn.env"
rc=0; run_fleet "$unsafe" "$scratch/i.out" "$scratch/i.err" --skip-backup || rc=$?
check "(I) unsafe serve token fails closed before curl auth" bash -c '
  [ "$1" -ne 0 ] && grep -q "unsafe characters" "$2" \
  && ! grep -q "CANARY_UNSAFE" "$2" "$3" "$4" 2>/dev/null \
  && ! grep -q "Authorization" "$4" 2>/dev/null
' _ "$rc" "$scratch/i.err" "$scratch/i.out" "$unsafe/gcp-edge/curl-argv.log"

# J. fleet-sync-node redacts userinfo for any URL scheme
sn_out=$(bash "$repo/scripts/fleet-sync-node.sh" --check \
  --spawn-sha "$(printf 'a%.0s' {1..40})" --node-sha "$(printf 'b%.0s' {1..40})" \
  --artifacts 'ftp://user:s3cret@evil.example/a' 2>&1 || true)
check "(J) fleet-sync-node redacts non-https URL userinfo" bash -c '
  [[ "$1" == *"<redacted>@evil.example"* && "$1" != *"s3cret"* && "$1" != *"user:"* ]]
' _ "$sn_out"

finish_suite "test-fleet-rollout"
