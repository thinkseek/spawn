#!/usr/bin/env bash
# Unified dual-host Spawn rollout: gcp-edge control plane -> orb aarch64 worker
# -> missions anchor + 3-slot controller -> final alignment.
# Usage: scripts/fleet-rollout.sh <tag> [options]  (-h|--help for usage)
# Exit codes: 0 aligned/dry-run, 1 phase failed closed, 2 usage error.
set -euo pipefail

# shellcheck disable=SC2034
prog=fleet-rollout die_prefix="" usage_src=${BASH_SOURCE[0]}
# shellcheck source=scripts/lib-common.sh disable=SC1091
. "$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)/lib-common.sh"
require_bash44 "$prog"

tag="" gcp_host=${SPAWN_FLEET_GCP_HOST:-gcp-edge} orb_host=${SPAWN_FLEET_ORB_HOST:-orb} dry_run=0 skip_backup=0
ssh_bin=${SPAWN_FLEET_SSH:-ssh} ssh_opts=()
repo_dir=${SPAWN_FLEET_REPO_DIR:-\$HOME/spawn} rsi_dir=${SPAWN_FLEET_RSI_DIR:-\$HOME/.local/share/spawn-rsi}
gcp_token_file="" truth_url=${SPAWN_FLEET_TRUTH_URL:-http://127.0.0.1:8787/api/features/truth}
home_url=${SPAWN_FLEET_HOME_URL:-} home_timeout_secs=${SPAWN_FLEET_HOME_TIMEOUT:-30}
release_base_url=${SPAWN_FLEET_RELEASE_BASE:-https://github.com/thinkseek/spawn/releases/download}
artifact_dir=${SPAWN_FLEET_ARTIFACT_DIR:-} anchor=${SPAWN_FLEET_ANCHOR:-08838425}
missions_git="" missions_source=${SPAWN_FLEET_MISSIONS_SOURCE:-} controller_dir="" controller_git_dir=""
controller_name=${SPAWN_FLEET_CONTROLLER_NAME:-spawn} nodes_expected=${SPAWN_FLEET_NODES_EXPECTED:-5}
worker_settle_secs=${SPAWN_FLEET_WORKER_SETTLE:-5} probe_retries=${SPAWN_FLEET_PROBE_RETRIES:-3} probe_interval=${SPAWN_FLEET_PROBE_INTERVAL:-1}

declare -A val_flags=(
  [--gcp-host]=gcp_host [--orb-host]=orb_host [--ssh]=ssh_bin [--repo-dir]=repo_dir [--rsi-dir]=rsi_dir
  [--gcp-token-file]=gcp_token_file [--truth-url]=truth_url [--home-url]=home_url [--home-timeout-secs]=home_timeout_secs
  [--release-base-url]=release_base_url [--artifact-dir]=artifact_dir [--anchor]=anchor [--missions-git]=missions_git
  [--missions-source]=missions_source [--controller-dir]=controller_dir [--controller-git-dir]=controller_git_dir
  [--controller-name]=controller_name [--nodes-expected]=nodes_expected [--worker-settle-secs]=worker_settle_secs
  [--probe-retries]=probe_retries [--probe-interval]=probe_interval
)
while [ "$#" -gt 0 ]; do
  if [ -n "${val_flags[$1]+x}" ]; then
    if [ "$#" -lt 2 ] || [ -z "$2" ]; then die_usage "$1 requires a non-empty value"; fi
    printf -v "${val_flags[$1]}" '%s' "$2"; shift 2
  else
    case "$1" in
      --dry-run) dry_run=1; shift ;; --skip-backup) skip_backup=1; shift ;;
      --ssh-opt) if [ "$#" -lt 2 ] || [ -z "$2" ]; then die_usage "$1 requires a value"; fi; ssh_opts+=("$2"); shift 2 ;;
      -h | --help) usage ;; --) shift; break ;; -*) die_usage "unknown argument: $1" ;;
      *) if [ -z "$tag" ]; then tag=$1; else die_usage "unexpected argument: $1"; fi; shift ;;
    esac
  fi
done

[ -n "$gcp_token_file" ] || gcp_token_file="$rsi_dir/spawn.env"
[ -n "$missions_git" ] || missions_git="$rsi_dir/missions/spawn.git"
[ -n "$controller_dir" ] || controller_dir="$rsi_dir/controllers"
[ -n "$controller_git_dir" ] || controller_git_dir="$repo_dir"
if [ -z "$home_url" ]; then
  [[ "$truth_url" == *"/api/features/truth"* ]] && home_url="${truth_url/\/api\/features\/truth/\/api\/home}" || home_url="http://127.0.0.1:8787/api/home"
fi
if [[ "$home_url" == *"/api/home"* ]]; then agents_url="${home_url/\/api\/home/\/api\/agents}"
elif [[ "$truth_url" == *"/api/features/truth"* ]]; then agents_url="${truth_url/\/api\/features\/truth/\/api\/agents}"
else agents_url="http://127.0.0.1:8787/api/agents"; fi
is_loopback_http() { [[ "$1" =~ ^http://(127\.0\.0\.1|localhost|\[::1\])(:[0-9]{1,5})?(/[^[:space:]]*)?$ ]]; }
require_https_url() {
  local label=$1 url=$2
  [[ "$url" == https://* ]] && return 0
  [[ "$label" != release-base-url ]] && is_loopback_http "$url" && return 0
  die_usage "$label must use https://: $(redact_url "$url")"
}
require_https_url truth-url "$truth_url"
require_https_url home-url "$home_url"
require_https_url agents-url "$agents_url"
require_https_url release-base-url "$release_base_url"

[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+-[0-9a-f]{8}$ ]] || die_usage "tag must look like v<major>.<minor>.<rev>-<8 lowercase hex>, got '$tag'"
[[ "$anchor" =~ ^[0-9a-f]{4,40}$ ]] || die_usage "--anchor must be a hex git SHA prefix, got '$anchor'"
for n in "$nodes_expected" "$worker_settle_secs" "$probe_retries" "$probe_interval" "$home_timeout_secs"; do
  [[ "$n" =~ ^[0-9]+$ ]] || die_usage "numeric option must be a whole number, got '$n'"
done
if [ "$nodes_expected" -lt 1 ] || [ "$probe_retries" -lt 1 ]; then
  die_usage "--nodes-expected and --probe-retries must be >= 1"
fi
for v in "$gcp_host" "$orb_host" "$repo_dir" "$rsi_dir" "$gcp_token_file" "$truth_url" "$home_url" "$artifact_dir" "$release_base_url" "$missions_git" "$missions_source" "$controller_dir" "$controller_git_dir" "$controller_name"; do
  case "$v" in *[[:cntrl:]]*) die_usage "operator-supplied flag values must not contain newlines or control characters" ;; esac
done
case "$gcp_host" in -*) die_usage "--gcp-host must not start with '-'" ;; esac
case "$orb_host" in -*) die_usage "--orb-host must not start with '-'" ;; esac

# Escape a value for safe insertion inside a double-quoted remote shell string.
# Literal $HOME in the built-in defaults is preserved so the remote host expands it.
dq_esc() {
  local v=$1
  v=${v//\$HOME/__SPAWN_REMOTE_HOME__}
  v=${v//\\/\\\\}
  v=${v//\"/\\\"}
  v=${v//\$/\\\$}
  v=${v//\`/\\\`}
  v=${v//__SPAWN_REMOTE_HOME__/\$HOME}
  printf '%s' "$v"
}

[ -z "${SPAWN_DATABASE_URL:-}" ] || ssh_opts+=(-o SendEnv=SPAWN_DATABASE_URL)
trap 'unset SPAWN_DATABASE_URL 2>/dev/null || true' EXIT

ssh_run() { [ "$dry_run" -eq 1 ] && { printf '[dry-run] ssh %s ::\n%s\n' "$1" "$2"; return 0; }; "$ssh_bin" "${ssh_opts[@]+"${ssh_opts[@]}"}" "$1" "$2"; }
ssh_capture() { [ "$dry_run" -eq 1 ] && { printf '[dry-run] ssh %s :: %s\n' "$1" "$2" >&2; printf '%s' "${3:-}"; return 0; }; "$ssh_bin" "${ssh_opts[@]+"${ssh_opts[@]}"}" "$1" "$2"; }
render_tpl() {
  local tpl=$1 pair key val; shift
  for pair in "$@"; do
    key=${pair%%=*}; val=$(dq_esc "${pair#*=}")
    tpl=${tpl//"__${key}__"/$val}
  done
  printf '%s' "$tpl"
}
gcp_target_head() { ssh_capture "$gcp_host" "jq -r '.head // empty' \"$(dq_esc "$rsi_dir")/releases/$tag/feature-landings.json\"" "0000000000000000000000000000000000000000" | tr -d '[:space:]'; }

phase_gcp_control_plane() {
  say "phase 1/4: gcp-edge ($gcp_host) control-plane upgrade to $tag with Feature Map contract gate"
  local backup_flag=""; [ "$skip_backup" -eq 0 ] || backup_flag="--skip-backup"
  ssh_run "$gcp_host" "\"$(dq_esc "$rsi_dir")/releases/$tag/spawn\" ops upgrade --rsi-dir \"$(dq_esc "$rsi_dir")\" --role control-plane --version \"$tag\" --verify-feature-contract --serve-token-file \"$(dq_esc "$gcp_token_file")\" --probe-retries \"$probe_retries\" --probe-interval \"$probe_interval\" $backup_flag" ||
    die "gcp-edge control-plane rollout to $tag failed; aborting before orb and controller steps (orb $orb_host untouched)"
  say "gcp-edge control-plane is on $tag and passed the Feature Map contract"
}

phase_orb_worker() {
  say "phase 2/4: orb ($orb_host) aarch64 worker $tag (tarball verify + worker self-upgrade)"
  local tpl script
  tpl=$(cat <<'REMOTE_ORB'
set -euo pipefail
tag="__TAG__" rsi="__RSI_DIR__" artifact_dir="__ARTIFACT_DIR__" release_base="__RELEASE_BASE__"
stage="$rsi/.fleet-stage-$tag" rel="$rsi/releases/$tag"; mkdir -p "$stage" "$rel"
if [ -n "$artifact_dir" ]; then cp -- "$artifact_dir/spawn-linux-aarch64.tar.gz" "$artifact_dir/SHA256SUMS.aarch64" "$stage/"
else
  curl -q -fsSL --proto '=https' --proto-redir '=https' --max-redirs 3 --retry 3 --max-time 600 --speed-limit 32768 --speed-time 60 -o "$stage/spawn-linux-aarch64.tar.gz" "$release_base/$tag/spawn-linux-aarch64.tar.gz"
  curl -q -fsSL --proto '=https' --proto-redir '=https' --max-redirs 3 --retry 3 --max-time 120 --speed-limit 32768 --speed-time 60 -o "$stage/SHA256SUMS.aarch64" "$release_base/$tag/SHA256SUMS.aarch64"
fi
(cd "$stage" && sha256sum -c --strict SHA256SUMS.aarch64)
tar --no-same-owner --no-same-permissions -xzf "$stage/spawn-linux-aarch64.tar.gz" -C "$rel"
for b in spawn spawn-hc spawn-node-gateway spawn-node; do [ -e "$rel/$b" ] && chmod 0755 "$rel/$b" 2>/dev/null || true; done
rm -f -- "$stage/spawn-linux-aarch64.tar.gz" "$stage/SHA256SUMS.aarch64"; rmdir -- "$stage" 2>/dev/null || true
"$rel/spawn" ops upgrade --rsi-dir "$rsi" --role worker-node --version "$tag" --worker-settle-secs "__WORKER_SETTLE__" --probe-retries "__PROBE_RETRIES__" --probe-interval "__PROBE_INTERVAL__"
REMOTE_ORB
)
  script=$(render_tpl "$tpl" "TAG=$tag" "RSI_DIR=$rsi_dir" "ARTIFACT_DIR=$artifact_dir" "RELEASE_BASE=$release_base_url" "WORKER_SETTLE=$worker_settle_secs" "PROBE_RETRIES=$probe_retries" "PROBE_INTERVAL=$probe_interval")
  ssh_run "$orb_host" "$script" || die "orb worker rollout to $tag failed; gcp-edge is already on $tag"
  say "orb worker is on $tag"
}

phase_missions_controller() {
  say "phase 3/4: gcp-edge missions anchor fast-forward + 3-slot controller + mission moved"
  local target_head tpl ms out old_main="" new_main=""
  target_head=$(gcp_target_head)
  [ "$dry_run" -eq 1 ] || [[ "$target_head" =~ ^[0-9a-f]{40}$ ]] || die "gcp feature-landings.json .head for $tag is invalid: '${target_head:0:12}'"
  tpl=$(cat <<'REMOTE_MISSIONS'
set -euo pipefail
export GIT_DIR="__MISSIONS_GIT__"
anchor="__ANCHOR__" target="__TARGET_HEAD__" source="__MISSIONS_SOURCE__" tag="__TAG__"
old_main=$(git rev-parse --verify refs/heads/main 2>/dev/null || git rev-parse --verify main 2>/dev/null || true)
[ -n "$old_main" ] || { echo "missions: no main ref" >&2; exit 1; }
if ! git cat-file -e "$target^{commit}" 2>/dev/null; then [ -n "$source" ] && git fetch -q "$source" "$target" || { echo "missions: target $target missing" >&2; exit 1; }; fi
if ! git cat-file -e "$anchor^{commit}" 2>/dev/null && [ -n "$source" ] && [[ "$anchor" =~ ^[0-9a-f]{40}$ ]]; then git fetch -q "$source" "$anchor" || true; fi
git cat-file -e "$anchor^{commit}" 2>/dev/null || { echo "missions: anchor $anchor not present" >&2; exit 1; }
target_tree=$(git rev-parse "$target^{tree}")
new_commit=$(git commit-tree "$target_tree" -p "$old_main" -m "fleet rollout $tag: fast-forward missions to ${target:0:12} preserving anchor ${anchor:0:8}")
git merge-base --is-ancestor "$anchor" "$new_commit" || { echo "missions: anchor $anchor is NOT an ancestor of $new_commit" >&2; exit 1; }
git merge-base --is-ancestor "$old_main" "$new_commit" && [ -z "$(git diff "$target_tree" "$new_commit^{tree}")" ] || { echo "missions: ancestry/tree check failed" >&2; exit 1; }
git update-ref refs/heads/main "$new_commit" "$old_main"
echo "FLEET_MISSIONS_REF $old_main $new_commit"
echo "missions: main ${old_main:0:12} -> ${new_commit:0:12} tree=${target_tree:0:12} anchor=${anchor:0:8} ancestor=yes tree-diff=empty"
REMOTE_MISSIONS
)
  ms=$(render_tpl "$tpl" "MISSIONS_GIT=$missions_git" "ANCHOR=$anchor" "TARGET_HEAD=$target_head" "MISSIONS_SOURCE=$missions_source" "TAG=$tag")
  out=$(ssh_capture "$gcp_host" "$ms" "FLEET_MISSIONS_REF 0000000000000000000000000000000000000000 0000000000000000000000000000000000000000")
  printf '%s\n' "$out" | grep -v '^FLEET_MISSIONS_REF ' || true
  if [ "$dry_run" -ne 1 ]; then
    grep -q '^FLEET_MISSIONS_REF ' <<<"$out" || die "missions fast-forward did not report FLEET_MISSIONS_REF"
    read -r _ old_main new_main <<<"$(printf '%s\n' "$out" | grep '^FLEET_MISSIONS_REF ' | tail -n 1)"
    [[ "$old_main" =~ ^[0-9a-f]{40}$ && "$new_main" =~ ^[0-9a-f]{40}$ ]] || die "missions fast-forward reported invalid commit ids"
  fi
  ssh_run "$gcp_host" "SPAWN_BIN=\"$(dq_esc "$rsi_dir")/bin/spawn\" bash \"$(dq_esc "$repo_dir")/deploy/controller.sh\" update \"$(dq_esc "$controller_name")\" \"$(dq_esc "$controller_git_dir")\" \"$target_head\"" || die "controller.sh update failed"
  ssh_run "$gcp_host" "bash \"$(dq_esc "$repo_dir")/deploy/controller.sh\" verify \"$(dq_esc "$controller_name")\"" || die "controller.sh verify failed"
  if [ "$dry_run" -ne 1 ] && [ -n "$old_main" ] && [ -n "$new_main" ]; then
    ssh_run "$gcp_host" "\"$(dq_esc "$rsi_dir")/bin/spawn\" mission moved --source \"$(dq_esc "$missions_git")\" --from \"$old_main\" --to \"$new_main\"" || die "spawn mission moved failed"
    say "recorded spawn mission moved ${old_main:0:12} -> ${new_main:0:12}"
  fi
}

phase_align() {
  say "phase 4/4: final alignment check"
  local gcp_cur orb_cur gcp_tag orb_tag nodes_json node_active target_head tpl truth_script aligned=1
  gcp_cur=$(ssh_capture "$gcp_host" "readlink -- \"$(dq_esc "$rsi_dir")/current\"" "releases/$tag")
  orb_cur=$(ssh_capture "$orb_host" "readlink -- \"$(dq_esc "$rsi_dir")/current\"" "releases/$tag")
  gcp_tag=$(basename -- "$(printf '%s' "$gcp_cur" | tr -d '[:space:]')")
  orb_tag=$(basename -- "$(printf '%s' "$orb_cur" | tr -d '[:space:]')")
  nodes_json=$(ssh_capture "$gcp_host" "\"$(dq_esc "$rsi_dir")/bin/spawn\" node list --json" '[]')
  node_active=$(printf '%s' "$nodes_json" | jq -r '[.[] | select(.status == "active" or .state == "active")] | length' 2>/dev/null | tr -d '[:space:]' || echo 0)
  target_head=$(gcp_target_head)
  tpl=$(cat <<'REMOTE_TRUTH'
set -euo pipefail
url="__TRUTH_URL__" home_url="__HOME_URL__" agents_url="__AGENTS_URL__" token_file="__TOKEN_FILE__" expect_head="__EXPECT_HEAD__" home_timeout="__HOME_TIMEOUT__" tok=""
if [ -f "$token_file" ] && [ ! -L "$token_file" ]; then
  line=$(grep -E '^[[:space:]]*(export[[:space:]]+)?SPAWN_SERVE_TOKEN[[:space:]]*=' "$token_file" 2>/dev/null | tail -n 1 || true)
  if [ -n "$line" ]; then
    tok=$(printf '%s' "${line#*=}" | tr -d '\r' | sed -E 's/^[[:space:]]+//; s/[[:space:]]+$//')
    case "$tok" in \"*\") tok=${tok#\"}; tok=${tok%\"} ;; \'*\') tok=${tok#\'}; tok=${tok%\'} ;; esac
  else tok=$(tr -d '\r\n' <"$token_file"); fi
fi
case "$tok" in *\"*|*\\*|*$'\r'*|*$'\n'*) echo "truth alignment: serve token contains unsafe characters" >&2; exit 1 ;; esac
body=$(mktemp "${TMPDIR:-/tmp}/fleet-align.XXXXXX"); trap 'rm -f -- "$body"' EXIT
proto_for() { [[ "$1" =~ ^http://(127\.0\.0\.1|localhost|\[::1\])(:[0-9]{1,5})?(/[^[:space:]]*)?$ ]] && printf '=https,http' || printf '=https'; }
curl_get() {
  local proto extra=(); proto=$(proto_for "$1")
  [ "$proto" = "=https,http" ] && extra=(--noproxy '*')
  if [ -n "$tok" ]; then printf 'header = "Authorization: Bearer %s"\n' "$tok" | curl -q -sS --proto "$proto" --proto-redir '=https' --max-redirs 3 "${extra[@]+"${extra[@]}"}" --connect-timeout 5 --max-time 15 -K - -o "$body" -w '%{http_code}' "$1" 2>/dev/null || true
  else curl -q -sS --proto "$proto" --proto-redir '=https' --max-redirs 3 "${extra[@]+"${extra[@]}"}" --connect-timeout 5 --max-time 15 -o "$body" -w '%{http_code}' "$1" 2>/dev/null || true; fi
}
code=$(curl_get "$url"); [ "$code" = "200" ] || { echo "truth alignment: HTTP $code" >&2; exit 1; }
snap=$(jq -r '.snapshot_head // empty' "$body" 2>/dev/null || true) clean=$(jq -r '.purity.clean // empty' "$body" 2>/dev/null || true)
[ "$snap" = "$expect_head" ] && [ "$clean" = "true" ] || { echo "truth alignment failed: snap=${snap:0:12} clean=$clean" >&2; exit 1; }
echo "truth alignment ok: snapshot_head=${expect_head:0:12} purity.clean=true"

start_ts=$(date +%s) elapsed=0 home_ok=0 tone="unknown" reasons="[]" ao_r=0 ao_e=1 disk_lbl="unknown" disk_low="false"
while :; do
  code=$(curl_get "$home_url")
  if [ "$code" = "200" ] && jq -e 'type == "object"' "$body" >/dev/null 2>&1; then
    tone=$(jq -r '.system_status.tone // "unknown"' "$body") reasons=$(jq -c '.system_status.reasons // []' "$body")
    ao_r=$(jq -r '.always_on.running // 0' "$body") ao_e=$(jq -r '.always_on.expected // 1' "$body")
    disk_lbl=$(jq -r '.system_status.host_resources.disk.label // "unknown"' "$body")
    disk_low=$(jq -r 'if .system_status.host_resources.disk.low == true then "true" else "false" end' "$body")
    if jq -e '(.system_status.tone == "healthy") and ((.system_status.reasons | length) == 0) and ((.always_on.running // 0) >= (.always_on.expected // 1)) and (((.system_status.host_resources.disk.label // "") != "tmpdir") or ((.system_status.host_resources.disk.low // false) == true))' "$body" >/dev/null 2>&1; then
      elapsed=$(( $(date +%s) - start_ts )); home_ok=1; break
    fi
  else tone="http_${code:-err}" reasons="[]" ao_r=0 ao_e=1 disk_lbl="unknown" disk_low="false"; fi
  elapsed=$(( $(date +%s) - start_ts )); [ "$elapsed" -lt "$home_timeout" ] || break
  rem=$(( home_timeout - elapsed )); sleep $(( rem < 2 ? rem : 2 ))
done
[ "$home_ok" -eq 1 ] || { echo "home alignment failed after ${elapsed}s: http=${code:-err} tone=${tone} reasons=${reasons} always_on=${ao_r}/${ao_e} disk=${disk_lbl}(low=${disk_low})" >&2; exit 1; }
acode=$(curl_get "$agents_url")
[ "$acode" = "200" ] && jq -e 'type == "object" or type == "array"' "$body" >/dev/null 2>&1 || { echo "agents alignment failed: http=${acode:-err}" >&2; exit 1; }
echo "ALIGNMENT home tone=healthy recovery=${elapsed}s always_on=${ao_r}/${ao_e} disk=${disk_lbl}"
REMOTE_TRUTH
)
  truth_script=$(render_tpl "$tpl" "TRUTH_URL=$truth_url" "HOME_URL=$home_url" "AGENTS_URL=$agents_url" "TOKEN_FILE=$gcp_token_file" "EXPECT_HEAD=$target_head" "HOME_TIMEOUT=$home_timeout_secs")
  printf 'ALIGNMENT tag=%s\nALIGNMENT %s current=%s (%s)\nALIGNMENT %s current=%s (%s)\nALIGNMENT nodes active=%s/%s\n' \
    "$tag" "$gcp_host" "$gcp_tag" "${gcp_cur//$'\n'/ }" "$orb_host" "$orb_tag" "${orb_cur//$'\n'/ }" "$node_active" "$nodes_expected"
  if [ "$dry_run" -eq 1 ]; then
    printf '[dry-run] would run truth/home/agents alignment on %s against %s, %s, %s (timeout=%ss)\n' "$gcp_host" "$truth_url" "$home_url" "$agents_url" "$home_timeout_secs"
    say "dry-run plan complete; no host was changed"; return 0
  fi
  [ "$gcp_tag" = "$tag" ] || { warn "alignment: $gcp_host current=$gcp_tag != $tag"; aligned=0; }
  [ "$orb_tag" = "$tag" ] || { warn "alignment: $orb_host current=$orb_tag != $tag"; aligned=0; }
  if ! [[ "$node_active" =~ ^[0-9]+$ ]] || [ "$node_active" -lt "$nodes_expected" ]; then
    warn "alignment: active nodes $node_active < $nodes_expected"; aligned=0
  fi
  ssh_run "$gcp_host" "$truth_script" || { warn "alignment: Feature Map truth/purity check failed on $gcp_host"; aligned=0; }
  if [ "$aligned" -eq 1 ]; then say "ROLLOUT ALIGNED: $gcp_host == $orb_host == $tag; nodes $node_active/$nodes_expected; truth purity clean"
  else die "rollout finished but alignment check failed"; fi
}

say "fleet rollout tag=$tag gcp=$gcp_host orb=$orb_host dry_run=$dry_run skip_backup=$skip_backup"
[ "$dry_run" -eq 0 ] || say "DRY RUN: printing the ordered plan; no ssh command will be executed"
phase_gcp_control_plane; phase_orb_worker; phase_missions_controller; phase_align
say "fleet rollout complete for $tag"
