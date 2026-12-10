#!/usr/bin/env bash
# Unified dual-host Spawn rollout: gcp-edge control plane -> orb aarch64 worker
# -> missions anchor + 3-slot controller -> final alignment.
#
#   scripts/fleet-rollout.sh <tag> [options]
#
# <tag> must be a release tag of the form v<major>.<minor>.<rev>-<8 lowercase
# hex>, e.g. v0.1.1458-fd507d05 or legacy v0.1.0-fd507d05 (the 8-hex suffix is
# the spawn commit the release was built from). The script orchestrates the already-verified workflow over SSH and is
# deliberately a thin, fail-closed conductor: every host action is performed
# by the repository's own deploy/ scripts and by small, reviewed git/curl
# snippets. It never runs a host mutation after an earlier phase failed.
#
# Phases (strict order):
#   1. Validate <tag> and options.
#   2. gcp-edge (--gcp-host, default alias `gcp-edge`): run
#      deploy/self-upgrade.sh --role control-plane --version <tag> with
#      --verify-feature-contract and --serve-token-file (default
#      ~/.local/share/spawn-rsi/spawn.env). SPAWN_DATABASE_URL is forwarded
#      only through the environment (ssh SendEnv / inherited env), never
#      interpolated into a command string or written to disk, and unset on
#      exit. The self-upgrade's own contract gate auto-rolls-back on a bad
#      Feature Map; any nonzero gcp result aborts the whole rollout so orb is
#      never touched.
#   3. orb (--orb-host, default alias `orb`): fetch (or copy from
#      --artifact-dir) spawn-linux-aarch64.tar.gz + SHA256SUMS.aarch64, verify
#      the tarball checksum, extract into releases/<tag>, and run
#      deploy/self-upgrade.sh --role worker-node --version <tag>.
#   4. Back on gcp-edge: fast-forward missions/spawn.git with `git
#      commit-tree` onto the release head while keeping the root anchor
#      08838425 as an ancestor, proving the new commit's tree is exactly the
#      target tree (empty tree-diff); update the 3-slot controllers/spawn via
#      deploy/controller.sh update + verify; record the move with
#      `spawn mission moved`.
#   5. Print the alignment check: gcp-edge current == orb current == <tag>,
#      <nodes-expected>/<nodes-expected> active nodes (`spawn node list
#      --json`), and /api/features/truth snapshot head + purity.clean.
#
# Options:
#   --gcp-host <ssh-alias>        Control-plane host (default: gcp-edge;
#                                 $SPAWN_FLEET_GCP_HOST)
#   --orb-host <ssh-alias>        aarch64 worker host (default: orb;
#                                 $SPAWN_FLEET_ORB_HOST)
#   --dry-run                     Print the ordered remote commands and run
#                                 nothing (no ssh invocation, no mutation)
#   --skip-backup                 Pass --skip-backup to the gcp self-upgrade
#   --ssh <cmd>                   SSH command override (default: ssh;
#                                 $SPAWN_FLEET_SSH) — used by the hermetic
#                                 mock-SSH test suite
#   --ssh-opt <opt>               Extra ssh option (repeatable), e.g.
#                                 -o BatchMode=yes
#   --repo-dir <path>             Spawn checkout on each host containing
#                                 deploy/ (default: $HOME/spawn on the host;
#                                 $SPAWN_FLEET_REPO_DIR)
#   --rsi-dir <path>              RSI dir on each host (default:
#                                 $HOME/.local/share/spawn-rsi on the host;
#                                 $SPAWN_FLEET_RSI_DIR)
#   --gcp-token-file <path>       Serve token/spawn.env file on gcp
#                                 (default: <rsi>/spawn.env)
#   --truth-url <url>             Truth endpoint for the final purity check
#                                 (default: http://127.0.0.1:8787/api/features/truth)
#   --release-base-url <url>      Release download base (default:
#                                 https://github.com/thinkseek/spawn/releases/download)
#   --artifact-dir <dir>          Offline dir holding spawn-linux-aarch64.tar.gz
#                                 and SHA256SUMS.aarch64; orb copies instead of
#                                 fetching (hermetic/airgap)
#   --anchor <sha>                Missions root ancestor to preserve
#                                 (default: 08838425; $SPAWN_FLEET_ANCHOR)
#   --missions-git <path>         Bare missions repo on gcp
#                                 (default: <rsi>/missions/spawn.git)
#   --missions-source <path|url>  Git source to fetch the target/anchor objects
#                                 from if missing in the bare repo
#   --controller-dir <path>       Controllers dir (default: <rsi>/controllers)
#   --controller-git-dir <path>    Git checkout controller.sh builds from
#                                 (default: <repo-dir>)
#   --controller-name <name>      Controller name (default: spawn)
#   --nodes-expected <n>          Expected active nodes (default: 5)
#   --worker-settle-secs <n>      orb worker settle window (default: 5)
#   --probe-retries <n>           self-upgrade probe retries (default: 3)
#   --probe-interval <secs>       self-upgrade probe interval (default: 1)
#   -h, --help                    This help
#
# Exit codes: 0 rollout complete and aligned (or --dry-run plan printed);
#              1 a phase failed closed / final alignment mismatch; 2 usage error.
#
# This script prints no secrets: the DSN is never placed in a command string
# or log, and the serve token is only referenced by its remote file path.

set -euo pipefail

if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 4 ]; }; then
  echo "fleet-rollout: bash >= 4.4 is required" >&2
  exit 1
fi

prog=fleet-rollout
say() { printf '%s: %s\n' "$prog" "$*"; }
warn() { printf '%s: %s\n' "$prog" "$*" >&2; }
die() { warn "$*"; exit 1; }
die_usage() { warn "$*"; exit 2; }
usage() {
  sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//' >&2
  exit 2
}

# --- defaults (paths containing a literal $HOME are expanded by the REMOTE
# shell after ssh, so the same command works for every host's user) ----------
tag=""
gcp_host=${SPAWN_FLEET_GCP_HOST:-gcp-edge}
orb_host=${SPAWN_FLEET_ORB_HOST:-orb}
dry_run=0
skip_backup=0
ssh_bin=${SPAWN_FLEET_SSH:-ssh}
ssh_opts=()
# Defaults keep a literal `$HOME/...` expression: it must expand on the REMOTE
# host inside the ssh command, not in this conductor process. Env/CLI overrides
# are used verbatim (typically absolute paths).
repo_dir=${SPAWN_FLEET_REPO_DIR:-\$HOME/spawn}
rsi_dir=${SPAWN_FLEET_RSI_DIR:-\$HOME/.local/share/spawn-rsi}
gcp_token_file=""
truth_url=${SPAWN_FLEET_TRUTH_URL:-http://127.0.0.1:8787/api/features/truth}
release_base_url=${SPAWN_FLEET_RELEASE_BASE:-https://github.com/thinkseek/spawn/releases/download}
artifact_dir=${SPAWN_FLEET_ARTIFACT_DIR:-}
anchor=${SPAWN_FLEET_ANCHOR:-08838425}
missions_git=""
missions_source=${SPAWN_FLEET_MISSIONS_SOURCE:-}
controller_dir=""
controller_git_dir=""
controller_name=${SPAWN_FLEET_CONTROLLER_NAME:-spawn}
nodes_expected=${SPAWN_FLEET_NODES_EXPECTED:-5}
worker_settle_secs=${SPAWN_FLEET_WORKER_SETTLE:-5}
probe_retries=${SPAWN_FLEET_PROBE_RETRIES:-3}
probe_interval=${SPAWN_FLEET_PROBE_INTERVAL:-1}

need_val() {
  [ "$#" -ge 2 ] && [ -n "$2" ] || die_usage "$1 requires a non-empty value"
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --gcp-host) need_val "$@"; gcp_host=$2; shift 2 ;;
    --orb-host) need_val "$@"; orb_host=$2; shift 2 ;;
    --dry-run) dry_run=1; shift ;;
    --skip-backup) skip_backup=1; shift ;;
    --ssh) need_val "$@"; ssh_bin=$2; shift 2 ;;
    --ssh-opt) need_val "$@"; ssh_opts+=("$2"); shift 2 ;;
    --repo-dir) need_val "$@"; repo_dir=$2; shift 2 ;;
    --rsi-dir) need_val "$@"; rsi_dir=$2; shift 2 ;;
    --gcp-token-file) need_val "$@"; gcp_token_file=$2; shift 2 ;;
    --truth-url) need_val "$@"; truth_url=$2; shift 2 ;;
    --release-base-url) need_val "$@"; release_base_url=$2; shift 2 ;;
    --artifact-dir) need_val "$@"; artifact_dir=$2; shift 2 ;;
    --anchor) need_val "$@"; anchor=$2; shift 2 ;;
    --missions-git) need_val "$@"; missions_git=$2; shift 2 ;;
    --missions-source) need_val "$@"; missions_source=$2; shift 2 ;;
    --controller-dir) need_val "$@"; controller_dir=$2; shift 2 ;;
    --controller-git-dir) need_val "$@"; controller_git_dir=$2; shift 2 ;;
    --controller-name) need_val "$@"; controller_name=$2; shift 2 ;;
    --nodes-expected) need_val "$@"; nodes_expected=$2; shift 2 ;;
    --worker-settle-secs) need_val "$@"; worker_settle_secs=$2; shift 2 ;;
    --probe-retries) need_val "$@"; probe_retries=$2; shift 2 ;;
    --probe-interval) need_val "$@"; probe_interval=$2; shift 2 ;;
    -h | --help) usage ;;
    --) shift; break ;;
    -*) die_usage "unknown argument: $1" ;;
    *)
      if [ -z "$tag" ]; then tag=$1; else die_usage "unexpected argument: $1"; fi
      shift
      ;;
  esac
done

# Derived remote paths (literal $HOME expressions stay for remote expansion).
[ -n "$gcp_token_file" ] || gcp_token_file="$rsi_dir/spawn.env"
[ -n "$missions_git" ] || missions_git="$rsi_dir/missions/spawn.git"
[ -n "$controller_dir" ] || controller_dir="$rsi_dir/controllers"
[ -n "$controller_git_dir" ] || controller_git_dir="$repo_dir"

# --- validation -------------------------------------------------------------
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+-[0-9a-f]{8}$ ]] ||
  die_usage "tag must look like v<major>.<minor>.<rev>-<8 lowercase hex> (e.g. v0.1.1458-fd507d05), got '$tag'"
[[ "$anchor" =~ ^[0-9a-f]{4,40}$ ]] || die_usage "--anchor must be a hex git SHA prefix, got '$anchor'"
for n in "$nodes_expected" "$worker_settle_secs" "$probe_retries" "$probe_interval"; do
  [[ "$n" =~ ^[0-9]+$ ]] || die_usage "numeric option must be a whole number, got '$n'"
done
[ "$nodes_expected" -ge 1 ] || die_usage "--nodes-expected must be >= 1"
[ "$probe_retries" -ge 1 ] || die_usage "--probe-retries must be >= 1"

# The DSN is an in-memory environment value only: forward it over the ssh
# environment channel (SendEnv; the fake-SSH test executor inherits it) and
# never embed it in a remote command string. Unset on exit.
if [ -n "${SPAWN_DATABASE_URL:-}" ]; then
  ssh_opts+=(-o SendEnv=SPAWN_DATABASE_URL)
fi
cleanup_rollout() { unset SPAWN_DATABASE_URL 2>/dev/null || true; }
trap cleanup_rollout EXIT

# --- SSH execution ----------------------------------------------------------
# ssh_run <host> <remote-command-string>: stream the remote command's output and
# return its exit status. In --dry-run print the command and run nothing.
ssh_run() {
  local host=$1 cmd=$2
  if [ "$dry_run" -eq 1 ]; then
    printf '[dry-run] ssh %s ::\n%s\n' "$host" "$cmd"
    return 0
  fi
  "$ssh_bin" "${ssh_opts[@]+"${ssh_opts[@]}"}" "$host" "$cmd"
}

# ssh_capture <host> <remote-command-string> [dry-placeholder]: run and print
# stdout to the caller's substitution; stderr streams. Dry-run echoes the
# placeholder so plan rendering stays well-formed.
ssh_capture() {
  local host=$1 cmd=$2 placeholder=${3:-}
  if [ "$dry_run" -eq 1 ]; then
    printf '[dry-run] ssh %s :: %s\n' "$host" "$cmd" >&2
    printf '%s' "$placeholder"
    return 0
  fi
  "$ssh_bin" "${ssh_opts[@]+"${ssh_opts[@]}"}" "$host" "$cmd"
}

# render_template <template> <PLACEHOLDER> <value>: replace one __NAME__ token.
render_template() {
  local tpl=$1 placeholder=$2 value=$3
  local marker="__${placeholder}__"
  printf '%s' "${tpl//"$marker"/$value}"
}

# --- Phase 2: gcp-edge control plane ----------------------------------------
phase_gcp_control_plane() {
  say "phase 1/4: gcp-edge ($gcp_host) control-plane upgrade to $tag with Feature Map contract gate"
  local backup_flag=""
  [ "$skip_backup" -eq 1 ] && backup_flag="--skip-backup"
  local cmd
  cmd="bash \"$repo_dir/deploy/self-upgrade.sh\" \
--rsi-dir \"$rsi_dir\" \
--role control-plane \
--version \"$tag\" \
--verify-feature-contract \
--serve-token-file \"$gcp_token_file\" \
--probe-retries \"$probe_retries\" \
--probe-interval \"$probe_interval\" \
$backup_flag"
  if ! ssh_run "$gcp_host" "$cmd"; then
    die "gcp-edge control-plane rollout to $tag failed; aborting before orb and controller steps (orb $orb_host untouched)"
  fi
  say "gcp-edge control-plane is on $tag and passed the Feature Map contract"
}

# --- Phase 3: orb aarch64 worker --------------------------------------------
phase_orb_worker() {
  say "phase 2/4: orb ($orb_host) aarch64 worker $tag (tarball verify + worker self-upgrade)"
  local script
  script=$(cat <<'REMOTE_ORB'
set -euo pipefail
tag="__TAG__"
rsi="__RSI_DIR__"
repo="__REPO_DIR__"
artifact_dir="__ARTIFACT_DIR__"
release_base="__RELEASE_BASE__"
worker_settle="__WORKER_SETTLE__"
probe_retries="__PROBE_RETRIES__"
probe_interval="__PROBE_INTERVAL__"
stage="$rsi/.fleet-stage-$tag"
rel="$rsi/releases/$tag"
mkdir -p "$stage" "$rel"
if [ -n "$artifact_dir" ]; then
  # Hermetic/airgap source: the artifacts are already reachable on the host.
  cp -- "$artifact_dir/spawn-linux-aarch64.tar.gz" "$stage/"
  cp -- "$artifact_dir/SHA256SUMS.aarch64" "$stage/"
else
  curl -fsSL --retry 3 --max-time 600 --speed-limit 32768 --speed-time 60 \
    -o "$stage/spawn-linux-aarch64.tar.gz" \
    "$release_base/$tag/spawn-linux-aarch64.tar.gz"
  curl -fsSL --retry 3 --max-time 120 --speed-limit 32768 --speed-time 60 \
    -o "$stage/SHA256SUMS.aarch64" \
    "$release_base/$tag/SHA256SUMS.aarch64"
fi
# Fail closed on the tarball's own checksum (SHA256SUMS.aarch64 names the
# tarball with a single sha256sum line).
( cd "$stage" && sha256sum -c --strict SHA256SUMS.aarch64 )
# The arm tarball ships a ./ layout with the inner SHA256SUMS the
# self-upgrade verifies strictly.
tar --no-same-owner --no-same-permissions -xzf "$stage/spawn-linux-aarch64.tar.gz" -C "$rel"
chmod 0755 "$rel/spawn" 2>/dev/null || true
for b in spawn-hc spawn-node-gateway spawn-node; do
  [ -e "$rel/$b" ] && chmod 0755 "$rel/$b" 2>/dev/null || true
done
rm -f -- "$stage/spawn-linux-aarch64.tar.gz" "$stage/SHA256SUMS.aarch64"
rmdir -- "$stage" 2>/dev/null || true
bash "$repo/deploy/self-upgrade.sh" \
  --rsi-dir "$rsi" --role worker-node --version "$tag" \
  --worker-settle-secs "$worker_settle" \
  --probe-retries "$probe_retries" --probe-interval "$probe_interval"
REMOTE_ORB
)
  script=$(render_template "$script" TAG "$tag")
  script=$(render_template "$script" RSI_DIR "$rsi_dir")
  script=$(render_template "$script" REPO_DIR "$repo_dir")
  script=$(render_template "$script" ARTIFACT_DIR "$artifact_dir")
  script=$(render_template "$script" RELEASE_BASE "$release_base_url")
  script=$(render_template "$script" WORKER_SETTLE "$worker_settle_secs")
  script=$(render_template "$script" PROBE_RETRIES "$probe_retries")
  script=$(render_template "$script" PROBE_INTERVAL "$probe_interval")
  if ! ssh_run "$orb_host" "$script"; then
    die "orb worker rollout to $tag failed; gcp-edge is already on $tag but the fleet is not aligned"
  fi
  say "orb worker is on $tag"
}

# --- Phase 4: missions anchor + 3-slot controller + mission moved -----------
# The missions fast-forward snippet runs on gcp. It builds the new main commit
# with `git commit-tree <target-tree> -p <old-main>` (a new first-parent
# landing commit carrying the release tree; history is never rewritten), then
# enforces: the root anchor is an ancestor of the new commit, the old main is
# an ancestor (fast-forward), and the new commit's tree is byte-identical to
# the target tree (empty `git diff`). Only then does it update refs/heads/main
# with the old value as a compare-and-swap, and prints FLEET_MISSIONS_REF.
missions_script() {
  cat <<'REMOTE_MISSIONS'
set -euo pipefail
git_dir="__MISSIONS_GIT__"
anchor="__ANCHOR__"
target="__TARGET_HEAD__"
source="__MISSIONS_SOURCE__"
tag="__TAG__"
export GIT_DIR="$git_dir"
old_main=$(git rev-parse --verify refs/heads/main 2>/dev/null || git rev-parse --verify main 2>/dev/null || true)
[ -n "$old_main" ] || { echo "missions: no main ref in $git_dir" >&2; exit 1; }
# Make sure the target and anchor objects are present (in production the
# missions repo is spawn-derived and already contains the root anchor; the
# source fetch is the hermetic/edge fallback). The target is always a full
# 40-hex head; the anchor may be an 8-hex prefix, which some git versions
# cannot fetch as a refspec, so a short anchor is validated by the ancestor
# gate against whatever the repo already has.
if ! git cat-file -e "$target^{commit}" 2>/dev/null; then
  [ -n "$source" ] || { echo "missions: target $target missing and no --missions-source" >&2; exit 1; }
  git fetch -q "$source" "$target"
fi
if ! git cat-file -e "$anchor^{commit}" 2>/dev/null; then
  if [ -n "$source" ] && [[ "$anchor" =~ ^[0-9a-f]{40}$ ]]; then
    git fetch -q "$source" "$anchor" || true
  fi
fi
if ! git cat-file -e "$anchor^{commit}" 2>/dev/null; then
  echo "missions: anchor $anchor is not present in $git_dir; cannot prove history preservation" >&2
  exit 1
fi
target_tree=$(git rev-parse "$target^{tree}")
new_commit=$(git commit-tree "$target_tree" -p "$old_main" \
  -m "fleet rollout $tag: fast-forward missions to ${target:0:12} preserving anchor ${anchor:0:8}")
# Preservation + fast-forward + exact-tree checks, all fail closed.
git merge-base --is-ancestor "$anchor" "$new_commit" || {
  echo "missions: anchor $anchor is NOT an ancestor of the new commit $new_commit" >&2; exit 1; }
git merge-base --is-ancestor "$old_main" "$new_commit" || {
  echo "missions: old main $old_main is not an ancestor of $new_commit (not a fast-forward)" >&2; exit 1; }
if [ -n "$(git diff "$target_tree" "$new_commit^{tree}")" ]; then
  echo "missions: tree-diff between target tree and commit tree is not empty" >&2; exit 1
fi
git update-ref refs/heads/main "$new_commit" "$old_main"
echo "FLEET_MISSIONS_REF $old_main $new_commit"
echo "missions: main ${old_main:0:12} -> ${new_commit:0:12} tree=${target_tree:0:12} anchor=${anchor:0:8} ancestor=yes tree-diff=empty"
REMOTE_MISSIONS
}

phase_missions_controller() {
  say "phase 3/4: gcp-edge missions anchor fast-forward + 3-slot controller + mission moved"
  local target_head
  target_head=$(ssh_capture "$gcp_host" \
    "jq -r '.head // empty' \"$rsi_dir/releases/$tag/feature-landings.json\"" \
    "0000000000000000000000000000000000000000")
  target_head=$(printf '%s' "$target_head" | tr -d '[:space:]')
  if [ "$dry_run" -ne 1 ]; then
    [[ "$target_head" =~ ^[0-9a-f]{40}$ ]] ||
      die "gcp feature-landings.json .head for $tag is not a valid 40-hex commit (got '${target_head:0:12}')"
  fi

  local ms script out old_main new_main
  ms=$(missions_script)
  ms=$(render_template "$ms" MISSIONS_GIT "$missions_git")
  ms=$(render_template "$ms" ANCHOR "$anchor")
  ms=$(render_template "$ms" TARGET_HEAD "$target_head")
  ms=$(render_template "$ms" MISSIONS_SOURCE "$missions_source")
  ms=$(render_template "$ms" TAG "$tag")
  out=$(ssh_capture "$gcp_host" "$ms" "FLEET_MISSIONS_REF 0000000000000000000000000000000000000000 0000000000000000000000000000000000000000")
  # Relay the remote procedure's human-readable result (the machine ref line
  # is consumed below); this keeps the rollout log honest about the anchor and
  # the empty tree-diff check.
  printf '%s\n' "$out" | grep -v '^FLEET_MISSIONS_REF ' || true
  if [ "$dry_run" -ne 1 ]; then
    if ! printf '%s\n' "$out" | grep -q '^FLEET_MISSIONS_REF '; then
      die "missions fast-forward on $gcp_host did not report FLEET_MISSIONS_REF"
    fi
    read -r _ old_main new_main <<<"$(printf '%s\n' "$out" | grep '^FLEET_MISSIONS_REF ' | tail -n 1)"
  else
    old_main=""
    new_main=""
  fi

  # 3-slot controller generation (legacy + per-arch gate slots) and its verify.
  local ctrl_update ctrl_verify moved_cmd
  ctrl_update="SPAWN_BIN=\"$rsi_dir/bin/spawn\" bash \"$repo_dir/deploy/controller.sh\" update \"$controller_name\" \"$controller_git_dir\" \"$target_head\""
  ctrl_verify="bash \"$repo_dir/deploy/controller.sh\" verify \"$controller_name\""
  if ! ssh_run "$gcp_host" "$ctrl_update"; then
    die "controller.sh update $controller_name @ ${target_head:0:12} failed on $gcp_host"
  fi
  if ! ssh_run "$gcp_host" "$ctrl_verify"; then
    die "controller.sh verify $controller_name failed on $gcp_host"
  fi

  if [ "$dry_run" -ne 1 ] && [ -n "$old_main" ] && [ -n "$new_main" ]; then
    moved_cmd="\"$rsi_dir/bin/spawn\" mission moved --source \"$missions_git\" --from \"$old_main\" --to \"$new_main\""
    if ! ssh_run "$gcp_host" "$moved_cmd"; then
      die "spawn mission moved ($old_main -> $new_main) failed on $gcp_host"
    fi
    say "recorded spawn mission moved ${old_main:0:12} -> ${new_main:0:12}"
  fi
}

# --- Phase 5: final alignment ------------------------------------------------
# Remote truth/purity snippet: safe token load (grep/parse the env file, never
# source), curl via `curl -K -` stdin config so the token stays out of argv,
# and strict head + purity assertions.
truth_align_script() {
  cat <<'REMOTE_TRUTH'
set -euo pipefail
url="__TRUTH_URL__"
token_file="__TOKEN_FILE__"
expect_head="__EXPECT_HEAD__"
tok=""
if [ -f "$token_file" ] && [ ! -L "$token_file" ]; then
  line=$(grep -E '^[[:space:]]*(export[[:space:]]+)?SPAWN_SERVE_TOKEN[[:space:]]*=' "$token_file" 2>/dev/null | tail -n 1 || true)
  if [ -n "$line" ]; then
    tok=${line#*=}
    tok=${tok%$'\r'}
    tok=$(printf '%s' "$tok" | sed -E 's/^[[:space:]]+//; s/[[:space:]]+$//')
    case "$tok" in
      \"*\") tok=${tok#\"}; tok=${tok%\"} ;;
      \'*\') tok=${tok#\'} ; tok=${tok%\'} ;;
    esac
  else
    tok=$(tr -d '\r\n' <"$token_file")
  fi
fi
body=$(mktemp "${TMPDIR:-/tmp}/fleet-truth.XXXXXX")
code=""
if [ -n "$tok" ]; then
  code=$(printf 'header = "Authorization: Bearer %s"\n' "$tok" \
    | curl -sS --connect-timeout 5 --max-time 15 -K - -o "$body" -w '%{http_code}' "$url" 2>/dev/null || true)
else
  code=$(curl -sS --connect-timeout 5 --max-time 15 -o "$body" -w '%{http_code}' "$url" 2>/dev/null || true)
fi
if [ "$code" != "200" ]; then
  rm -f -- "$body"; echo "truth alignment: HTTP $code (expected 200)" >&2; exit 1
fi
snap=$(jq -r '.snapshot_head // empty' "$body" 2>/dev/null || true)
clean=$(jq -r '.purity.clean // empty' "$body" 2>/dev/null || true)
rm -f -- "$body"
[ "$snap" = "$expect_head" ] || { echo "truth alignment: snapshot_head=${snap:0:12} != ${expect_head:0:12}" >&2; exit 1; }
[ "$clean" = "true" ] || { echo "truth alignment: purity.clean='$clean' (expected true)" >&2; exit 1; }
echo "truth alignment ok: snapshot_head=${expect_head:0:12} purity.clean=true"
REMOTE_TRUTH
}

phase_align() {
  say "phase 4/4: final alignment check"
  local gcp_cur orb_cur gcp_tag orb_tag nodes_json node_active truth_script
  gcp_cur=$(ssh_capture "$gcp_host" "readlink -- \"$rsi_dir/current\"" "releases/$tag")
  orb_cur=$(ssh_capture "$orb_host" "readlink -- \"$rsi_dir/current\"" "releases/$tag")
  gcp_tag=$(basename -- "$(printf '%s' "$gcp_cur" | tr -d '[:space:]')")
  orb_tag=$(basename -- "$(printf '%s' "$orb_cur" | tr -d '[:space:]')")

  nodes_json=$(ssh_capture "$gcp_host" "\"$rsi_dir/bin/spawn\" node list --json" '[]')
  node_active=$(printf '%s' "$nodes_json" | jq -r '[.[] | select(.status == "active" or .state == "active")] | length' 2>/dev/null || echo 0)
  node_active=$(printf '%s' "$node_active" | tr -d '[:space:]')

  local target_head
  target_head=$(ssh_capture "$gcp_host" \
    "jq -r '.head // empty' \"$rsi_dir/releases/$tag/feature-landings.json\"" \
    "0000000000000000000000000000000000000000")
  target_head=$(printf '%s' "$target_head" | tr -d '[:space:]')
  truth_script=$(truth_align_script)
  truth_script=$(render_template "$truth_script" TRUTH_URL "$truth_url")
  truth_script=$(render_template "$truth_script" TOKEN_FILE "$gcp_token_file")
  truth_script=$(render_template "$truth_script" EXPECT_HEAD "$target_head")

  local aligned=1
  printf 'ALIGNMENT tag=%s\n' "$tag"
  printf 'ALIGNMENT %s current=%s (%s)\n' "$gcp_host" "$gcp_tag" "${gcp_cur//$'\n'/ }"
  printf 'ALIGNMENT %s current=%s (%s)\n' "$orb_host" "$orb_tag" "${orb_cur//$'\n'/ }"
  printf 'ALIGNMENT nodes active=%s/%s\n' "$node_active" "$nodes_expected"
  if [ "$dry_run" -eq 1 ]; then
    printf '[dry-run] would run truth alignment on %s against %s\n' "$gcp_host" "$truth_url"
    say "dry-run plan complete; no host was changed"
    return 0
  fi
  [ "$gcp_tag" = "$tag" ] || { warn "alignment: $gcp_host current=$gcp_tag != $tag"; aligned=0; }
  [ "$orb_tag" = "$tag" ] || { warn "alignment: $orb_host current=$orb_tag != $tag"; aligned=0; }
  if ! [[ "$node_active" =~ ^[0-9]+$ ]] || [ "$node_active" -lt "$nodes_expected" ]; then
    warn "alignment: active nodes $node_active < expected $nodes_expected"; aligned=0
  fi
  if ! ssh_run "$gcp_host" "$truth_script"; then
    warn "alignment: Feature Map truth/purity check failed on $gcp_host"; aligned=0
  fi
  if [ "$aligned" -eq 1 ]; then
    say "ROLLOUT ALIGNED: $gcp_host == $orb_host == $tag; nodes $node_active/$nodes_expected; truth purity clean"
    return 0
  fi
  die "rollout finished but alignment check failed; inspect the hosts and the self-upgrade/watchdog records"
}

# --- main -------------------------------------------------------------------
say "fleet rollout tag=$tag gcp=$gcp_host orb=$orb_host dry_run=$dry_run skip_backup=$skip_backup"
if [ "$dry_run" -eq 1 ]; then
  say "DRY RUN: printing the ordered plan; no ssh command will be executed"
fi
phase_gcp_control_plane
phase_orb_worker
phase_missions_controller
phase_align
say "fleet rollout complete for $tag"
