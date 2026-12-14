#!/usr/bin/env bash
# Zero-downtime smooth self-upgrade for immutable Spawn releases (T0.3a).
#
#   deploy/self-upgrade.sh --role <control-plane|worker-node|unified> --version <tag> [options]
#   deploy/self-upgrade.sh --role <control-plane|worker-node|unified> --rollback [--reason <text>] [options]
#
# Layout under --rsi-dir (default ~/.local/share/spawn-rsi):
#   releases/<tag>/     spawn, [spawn-node-gateway], [spawn-hc], [spawn-node], [web/dist|web.tar.gz], SHA256SUMS
#   web-extracted/<tag>/ verified extracted web payload; current/previous/bin/*/web symlinks
#   upgrade-state.json, upgrade-audit.jsonl, upgrade-logs/<update_id>.log
#
# Exit codes:
#   0  upgraded cleanly, rolled back explicitly, or --dry-run verification passed
#   1  refused pre-switch (checksum, layout, tarball, db-blind, 0 active units, lock, backup)
#   2  usage / argument error
#   3  activation, restart, probe, or settle failed; automatic rollback succeeded
#   4  activation, restart, probe, or settle failed AND automatic rollback also failed

set -euo pipefail

if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 4 ]; }; then
  echo "self-upgrade: bash >= 4.4 is required" >&2
  exit 1
fi

UPGRADE_PROG=${UPGRADE_PROG:-self-upgrade}
_TMP_SUMS="" _TMP_CMD_OUT="" _TMP_CMD_ERR=""

cleanup_self_upgrade_tmp() {
  local f
  for f in "${_TMP_SUMS-}" "${_TMP_CMD_OUT-}" "${_TMP_CMD_ERR-}"; do
    if [ -n "$f" ] && [ -e "$f" ]; then rm -f -- "$f"; fi
  done
}

rm_tree() {
  local p
  for p in "$@"; do
    [ -e "$p" ] || [ -L "$p" ] || continue
    chmod -R u+rwX -- "$p" 2>/dev/null || true
    python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$p"
  done
}

is_reg_file() { [ -f "$1" ] && [ ! -L "$1" ]; }
is_real_dir() { [ -d "$1" ] && [ ! -L "$1" ]; }
path_exists() { [ -e "$1" ] || [ -L "$1" ]; }

redact_secrets_stream() {
  local pw='[Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Pp][Aa][Ss][Ss][Ww][Dd]|[Pp][Aa][Ss][Ss][Pp][Hh][Rr][Aa][Ss][Ee]'
  local tk='[Tt][Oo][Kk][Ee][Nn]|[Ss][Ee][Cc][Rr][Ee][Tt]|[Ss][Ee][Ss][Ss][Ii][Oo][Nn]'
  local ak='([Aa][Pp][Ii]|[Pp][Rr][Ii][Vv][Aa][Tt][Ee])[_-]?[Kk][Ee][Yy]|([Aa][Cc][Cc][Ee][Ss][Ss]|[Rr][Ee][Ff][Rr][Ee][Ss][Hh])[_-]?[Tt][Oo][Kk][Ee][Nn]'
  local cs='[Cc][Ll][Ii][Ee][Nn][Tt][_-]?[Ss][Ee][Cc][Rr][Ee][Tt]'
  local kv="($pw|$tk|$ak|$cs)" fl="($pw|$tk|$ak|$cs|[Kk][Ee][Yy])"
  local jk="(([Kk][Ee][Yy])|([A-Za-z0-9_.-]*[_-][Kk][Ee][Yy])|([A-Za-z0-9_.-]*($pw|$tk)))"
  local au='[Aa][Uu][Tt][Hh][Oo][Rr][Ii][Zz][Aa][Tt][Ii][Oo][Nn]' bb='[Bb][Ee][Aa][Rr][Ee][Rr]|[Bb][Aa][Ss][Ii][Cc]'
  local ck='([Ss][Ee][Tt]-)?[Cc][Oo][Oo][Kk][Ii][Ee]' dq='"([^"\\]|\\.)*"' sq="'[^']*'"
  sed -E \
    -e 's#[A-Za-z][A-Za-z0-9+.-]*://[^[:space:]"'\''<>]+#<url>#g' \
    -e "s#(${au}[[:space:]]*:[[:space:]]*)((${bb})[[:space:]]+)?[^[:space:]\"',;]+#\1<redacted>#g" \
    -e "s#(${ck}[[:space:]]*:[[:space:]]*)([A-Za-z0-9_.-]+=[^[:space:]\"',;]+([[:space:]]*;[[:space:]]*[A-Za-z0-9_.-]+=[^[:space:]\"',;]+)*|[^[:space:]\"',;]+)#\1<redacted>#g" \
    -e "s#(${bb})[[:space:]]+[^[:space:]\"',;]+#\1 <redacted>#g" \
    -e "s#(\"${jk}\"[[:space:]]*:[[:space:]]*)${dq}#\1\"<redacted>\"#g" \
    -e "s#('${jk}'[[:space:]]*:[[:space:]]*)${sq}#\1'<redacted>'#g" \
    -e "s#(--${fl}[[:space:]]+)(${dq}|${sq}|[^[:space:]\"',;]+)#\1<redacted>#g" \
    -e "s#(${kv}[[:space:]]*[:=][[:space:]]*)${dq}#\1\"<redacted>\"#g" \
    -e "s#(${kv}[[:space:]]*[:=][[:space:]]*)${sq}#\1'<redacted>'#g" \
    -e "s#(${kv}[[:space:]]*[:=][[:space:]]*)[^][:space:]\"',;}]+#\1<redacted>#g" \
    -e "s#(^|[^A-Za-z0-9])([Kk][Ee][Yy][[:space:]]*[:=][[:space:]]*)${dq}#\1\2\"<redacted>\"#g" \
    -e "s#(^|[^A-Za-z0-9])([Kk][Ee][Yy][[:space:]]*[:=][[:space:]]*)${sq}#\1\2'<redacted>'#g" \
    -e "s#(^|[^A-Za-z0-9])([Kk][Ee][Yy][[:space:]]*[:=][[:space:]]*)[^][:space:]\"',;}]+#\1\2<redacted>#g" \
    -e 's#(^|[^A-Za-z0-9_-])sk-[A-Za-z0-9._-]{4,}#\1<redacted>#g'
}

redact_secrets() { printf '%s' "${1-}" | tr '\n\r\t' '   ' | redact_secrets_stream; }
sanitize_text() { redact_secrets "${1-}" | head -c 300; }
say() { printf '%s: %s\n' "$UPGRADE_PROG" "$(redact_secrets "$*")"; }
warn() { printf '%s: %s\n' "$UPGRADE_PROG" "$(redact_secrets "$*")" >&2; }
die_usage() { warn "$*"; exit 2; }
die_refuse() { warn "refused: $*"; exit 1; }
usage() { sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//' >&2; exit 2; }

init_upgrade_defaults() {
  rsi_dir=${SPAWN_RSI_DIR:-${SPAWN_LIVE:-$HOME/.local/share/spawn-rsi}}
  unit_dir=${SPAWN_UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}
  role="" version="" rollback=0 reason="" dry_run=0 update_id=""
  systemd_run_cmd="systemd-run --user" units_csv="" units_set=0
  db_blind=${SPAWN_UPGRADE_DB_BLIND:-0}
  allow_no_active_units=${SPAWN_UPGRADE_ALLOW_NO_ACTIVE_UNITS:-0}
  serve_url=${SPAWN_UPGRADE_SERVE_URL:-http://127.0.0.1:8787/}
  serve_expect_codes=${SPAWN_UPGRADE_SERVE_EXPECT_CODES:-200}
  gateway_url=${SPAWN_UPGRADE_GATEWAY_URL:-http://127.0.0.1:18096/}
  gateway_expect_codes=${SPAWN_UPGRADE_GATEWAY_EXPECT_CODES:-200,400,401,403,404,405}
  verify_feature_contract=${SPAWN_UPGRADE_VERIFY_FEATURE_CONTRACT:-0}
  serve_token_file=${SPAWN_SERVE_TOKEN_FILE:-} serve_token=${SPAWN_SERVE_TOKEN:-}
  watchdog_truth_url="" pre_backup_cmd=${SPAWN_UPGRADE_PRE_BACKUP_CMD:-}
  backup_unit=${SPAWN_UPGRADE_BACKUP_UNIT:-} skip_backup=0
  skip_init_db=${SPAWN_UPGRADE_SKIP_INIT_DB:-0} skip_drain=0
  drain_timeout=${SPAWN_UPGRADE_DRAIN_TIMEOUT_SECS:-300}
  probe_retries=${SPAWN_UPGRADE_PROBE_RETRIES:-5}
  probe_interval=${SPAWN_UPGRADE_PROBE_INTERVAL:-1}
  probe_timeout=${SPAWN_UPGRADE_PROBE_TIMEOUT:-5}
  worker_settle_secs=${SPAWN_UPGRADE_WORKER_SETTLE_SECS:-5}
  watch_window_secs=${SPAWN_UPGRADE_WATCH_WINDOW_SECS:-600}
  systemctl_cmd=${SPAWN_UPGRADE_SYSTEMCTL:-systemctl --user}
  curl_cmd=${SPAWN_UPGRADE_CURL:-curl}
  control_units_default=${SPAWN_UPGRADE_CONTROL_UNITS:-spawn-node-gateway.service,spawn-serve.service}
  worker_units_default=${SPAWN_UPGRADE_WORKER_UNITS:-spawn-loop.service,spawn-integrate.service,spawn-node.service}
  unified_units_default=${SPAWN_UPGRADE_UNIFIED_UNITS:-${control_units_default},${worker_units_default}}
  LAST_PROBE_REASON=""
  STATE_UNITS=()
}

role_has_control_plane() { [ "$1" = "control-plane" ] || [ "$1" = "unified" ]; }
role_has_worker() { [ "$1" = "worker-node" ] || [ "$1" = "unified" ]; }
acquire_upgrade_lock() { exec 9>>"$rsi_dir/self-upgrade.lock"; flock -n 9; }
run_without_lock_fd() { (exec 9>&-; "$@"); }

run_without_lock_fd_redacted() {
  local mode=$1 out_tmp err_tmp rc=0
  shift
  out_tmp=$(mktemp "${TMPDIR:-/tmp}/spawn-self-upgrade-out.XXXXXX")
  chmod 0600 "$out_tmp"
  _TMP_CMD_OUT=$out_tmp
  if [ "$mode" = "stderr-only" ]; then
    run_without_lock_fd "$@" >/dev/null 2>"$out_tmp" || rc=$?
    [ ! -s "$out_tmp" ] || redact_secrets_stream <"$out_tmp" >&2
    rm -f -- "$out_tmp"
    _TMP_CMD_OUT=""
    return "$rc"
  fi
  err_tmp=$(mktemp "${TMPDIR:-/tmp}/spawn-self-upgrade-err.XXXXXX")
  chmod 0600 "$err_tmp"
  _TMP_CMD_ERR=$err_tmp
  run_without_lock_fd "$@" >"$out_tmp" 2>"$err_tmp" || rc=$?
  [ ! -s "$out_tmp" ] || redact_secrets_stream <"$out_tmp"
  [ ! -s "$err_tmp" ] || redact_secrets_stream <"$err_tmp" >&2
  rm -f -- "$out_tmp" "$err_tmp"
  _TMP_CMD_OUT="" _TMP_CMD_ERR=""
  return "$rc"
}

now_epoch() {
  if [ -n "${SPAWN_UPGRADE_NOW_EPOCH:-}" ]; then printf '%s' "$SPAWN_UPGRADE_NOW_EPOCH"; else date -u +%s; fi
}
format_utc_from_epoch() {
  date -u -d "@$1" "+$2" 2>/dev/null || date -u -r "$1" "+$2" 2>/dev/null || date -u "+$2"
}
iso_from_epoch() { format_utc_from_epoch "$1" '%Y-%m-%dT%H:%M:%SZ'; }
compact_utc_from_epoch() { format_utc_from_epoch "$1" '%Y%m%dT%H%M%SZ'; }
require_nonneg_int() {
  [[ "$2" =~ ^[0-9]+$ ]] || die_usage "$1 must be a non-negative integer, not '$2'"
  [ "$2" -ge "${3:-0}" ] || die_usage "$1 must be >= ${3:-0}, not '$2'"
}

split_cmd_array() {
  local -n _su_parts_ref=$2
  local -a parts=()
  IFS=' ' read -r -a parts <<<"$1"
  [ "${#parts[@]}" -gt 0 ] || die_usage "empty command override"
  _su_parts_ref=("${parts[@]}")
}
run_sysctl() { local -a _s=(); split_cmd_array "$systemctl_cmd" _s; "${_s[@]}" "$@"; }
sysctl_prop() { run_sysctl show -p "$1" --value "$2" 2>/dev/null || true; }
run_curl() { local -a _c=(); split_cmd_array "$curl_cmd" _c; run_without_lock_fd "${_c[@]}" "$@"; }

validate_release_tag() { [[ "$1" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] && [[ "$1" != */* ]]; }
link_release_tag() {
  local raw base parent_name
  [ -L "$1" ] || return 0
  raw=$(readlink -- "$1") || return 0
  raw=${raw%/}
  base=${raw##*/}
  parent_name=$(dirname -- "$raw")
  if [ "${parent_name##*/}" = "releases" ] && validate_release_tag "$base"; then printf '%s' "$base"; fi
}
atomic_symlink() {
  local parent base tmp
  parent=$(dirname -- "$2")
  base=$(basename -- "$2")
  mkdir -p "$parent"
  tmp="$parent/.${base}.tmp.$$"
  rm -f -- "$tmp"
  ln -s -- "$1" "$tmp"
  mv -Tf -- "$tmp" "$2"
}

validate_rel_path() { # <rel> <context> <strict_dot_dir: 0|1>
  local rel=$1 ctx=$2 strict=${3:-0}
  if [ "$strict" -eq 1 ]; then
    [ -n "$rel" ] || die_refuse "$ctx empty path"
    [[ "$rel" != . ]] || die_refuse "$ctx invalid '.' path"
    [[ "$rel" != */ ]] || die_refuse "$ctx directory path rejected: $rel"
  else
    [ -n "$rel" ] || return 0
  fi
  [[ "$rel" != /* ]] || die_refuse "$ctx absolute path rejected: $rel"
  [[ "$rel" != *\\* ]] || die_refuse "$ctx backslash rejected: $rel"
  case "/$rel/" in
    */../* | */./*)
      if [ "$strict" -eq 1 ] || [[ "/$rel/" == */../* ]]; then
        die_refuse "$ctx path traversal rejected: $rel"
      fi
      ;;
  esac
}

validate_web_tarball() {
  local tarball=$1 tz_out tv_out entry tz_count=0 tv_count=0 has_reg_file=0 line ftype perms mpath
  command -v tar >/dev/null 2>&1 || die_refuse "required tool not found in PATH: tar"
  tz_out=$(LC_ALL=C tar -tzf "$tarball" 2>/dev/null) || die_refuse "cannot list web.tar.gz: $tarball"
  tv_out=$(LC_ALL=C tar -tvzf "$tarball" 2>/dev/null) || die_refuse "cannot inspect web.tar.gz members: $tarball"
  [ -n "$tz_out" ] && [ -n "$tv_out" ] || die_refuse "web.tar.gz is empty: $tarball"
  while IFS= read -r entry; do
    [ -n "$entry" ] || continue
    tz_count=$((tz_count + 1))
    validate_rel_path "$entry" "web.tar.gz contains" 0
  done <<<"$tz_out"
  local tv_re='^([a-zA-Z-])([rwxstST-]{9})[+.]?[[:space:]]+[^[:space:]]+[[:space:]]+[0-9,]+[[:space:]]+'
  tv_re+='[0-9]{4}-[0-9]{2}-[0-9]{2}[[:space:]]+[0-9]{2}:[0-9]{2}(:[0-9]{2})?[[:space:]]+(.+)$'
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    tv_count=$((tv_count + 1))
    [[ "$line" =~ $tv_re ]] || die_refuse "web.tar.gz contains unparseable tar member listing"
    ftype=${BASH_REMATCH[1]} perms=${BASH_REMATCH[2]} mpath=${BASH_REMATCH[4]}
    case "$ftype" in
      -) has_reg_file=1 ;;
      d) ;;
      l | h) die_refuse "web.tar.gz rejects link member (type=$ftype): $mpath" ;;
      *) die_refuse "web.tar.gz rejects non-regular member (type=$ftype): $mpath" ;;
    esac
    [[ "$perms" != *[sS]* ]] || die_refuse "web.tar.gz rejects setuid/setgid permissions ($perms): $mpath"
    validate_rel_path "$mpath" "web.tar.gz contains" 0
  done <<<"$tv_out"
  [ "$tz_count" -eq "$tv_count" ] && [ "$has_reg_file" -eq 1 ] ||
    die_refuse "web.tar.gz contains no regular web assets"
}

parse_sums_rel_paths() {
  local sums_file=$1 strict_cr=${2:-0} line rel
  is_reg_file "$sums_file" || return 1
  while IFS= read -r line || [ -n "$line" ]; do
    if [[ "$line" == *$'\r' ]]; then [ "$strict_cr" -eq 1 ] && return 1; continue; fi
    [[ "$line" =~ ^[[:space:]]*(#|$) ]] && continue
    [[ "$line" =~ ^([0-9a-fA-F]{64})\ ([ \*])(.+)$ ]] || continue
    rel=${BASH_REMATCH[3]}
    while [[ "$rel" == ./* ]]; do rel=${rel#./}; done
    printf '%s\n' "$rel"
  done <"$sums_file"
}

verify_release() {
  local tag=$1 check_role=$2 release_dir="$rsi_dir/releases/$1" release_real sums_file
  validate_release_tag "$tag" || die_refuse "invalid release version tag '$tag'"
  is_real_dir "$release_dir" || die_refuse "release directory missing or symlink: $release_dir"
  release_real=$(readlink -f -- "$release_dir") || die_refuse "cannot resolve $release_dir"
  sums_file="$release_dir/SHA256SUMS"
  is_reg_file "$sums_file" && [ -s "$sums_file" ] || die_refuse "missing or empty SHA256SUMS in $release_dir"

  _TMP_SUMS=$(mktemp "${TMPDIR:-/tmp}/spawn-self-upgrade-sums.XXXXXX")
  : >"$_TMP_SUMS"
  local -A seen_paths=()
  local line lineno=0 hex rel target_real
  while IFS= read -r line || [ -n "$line" ]; do
    lineno=$((lineno + 1))
    [[ "$line" != *$'\r' ]] || die_refuse "SHA256SUMS:$lineno contains CR"
    [[ "$line" =~ ^[[:space:]]*(#|$) ]] && continue
    [[ "$line" =~ ^([0-9a-fA-F]{64})\ ([ \*])(.+)$ ]] || die_refuse "SHA256SUMS:$lineno is malformed"
    hex=${BASH_REMATCH[1]} rel=${BASH_REMATCH[3]}
    while [[ "$rel" == ./* ]]; do rel=${rel#./}; done
    validate_rel_path "$rel" "SHA256SUMS:$lineno" 1
    [ -z "${seen_paths[$rel]+x}" ] || die_refuse "SHA256SUMS:$lineno duplicate entry: $rel"
    seen_paths["$rel"]=1
    is_reg_file "$release_dir/$rel" || die_refuse "SHA256SUMS:$lineno missing or symlink file: $rel"
    target_real=$(readlink -f -- "$release_dir/$rel") || die_refuse "SHA256SUMS:$lineno cannot resolve $rel"
    case "$target_real" in
      "$release_real"/*) ;;
      *) die_refuse "SHA256SUMS:$lineno resolves outside release dir: $rel" ;;
    esac
    printf '%s  %s\n' "${hex,,}" "$rel" >>"$_TMP_SUMS"
  done <"$sums_file"

  [ "${#seen_paths[@]}" -gt 0 ] || die_refuse "SHA256SUMS contains no entries"
  (cd "$release_dir" && sha256sum -c --strict "$_TMP_SUMS" >/dev/null 2>&1) ||
    die_refuse "SHA256SUMS checksum verification failed for release $tag"
  rm -f -- "$_TMP_SUMS"
  _TMP_SUMS=""

  local bin entry base
  [ -n "${seen_paths[spawn]+x}" ] || die_refuse "SHA256SUMS missing required entry 'spawn'"
  [ -x "$release_dir/spawn" ] || die_refuse "release binary not executable: $release_dir/spawn"
  if role_has_control_plane "$check_role"; then
    [ -n "${seen_paths[spawn-node-gateway]+x}" ] ||
      die_refuse "SHA256SUMS missing required control-plane binary 'spawn-node-gateway'"
    [ -x "$release_dir/spawn-node-gateway" ] ||
      die_refuse "release binary not executable: $release_dir/spawn-node-gateway"
  fi
  for bin in spawn-node-gateway spawn-hc spawn-node; do
    path_exists "$release_dir/$bin" || continue
    [ -n "${seen_paths[$bin]+x}" ] || die_refuse "present binary '$bin' is missing from SHA256SUMS"
    is_reg_file "$release_dir/$bin" && [ -s "$release_dir/$bin" ] && [ -x "$release_dir/$bin" ] ||
      die_refuse "release binary '$bin' must be a non-empty regular executable file"
  done

  shopt -s nullglob dotglob
  for entry in "$release_dir"/*; do
    base=$(basename -- "$entry")
    case "$base" in . | .. | SHA256SUMS | web) continue ;; esac
    local root_err=""
    if [ -L "$entry" ]; then root_err="symlink entry rejected in release root: $base"
    elif [ -d "$entry" ]; then root_err="unlisted directory rejected in release root: $base"
    elif [ ! -f "$entry" ]; then root_err="non-regular entry rejected in release root: $base"
    elif [ -z "${seen_paths[$base]+x}" ]; then root_err="unverified entry in release root missing from SHA256SUMS: $base"
    elif [ "$base" != "web.tar.gz" ] && [ -x "$entry" ] && [ ! -s "$entry" ]; then root_err="release executable '$base' must be non-empty"
    fi
    if [ -n "$root_err" ]; then shopt -u nullglob dotglob; die_refuse "$root_err"; fi
  done
  shopt -u nullglob dotglob

  local has_web_tar=0 has_web_dist_entry=0 has_any_web_entry=0 key
  [ -n "${seen_paths[web.tar.gz]+x}" ] && has_web_tar=1
  for key in "${!seen_paths[@]}"; do
    case "$key" in
      web/dist/*) has_web_dist_entry=1; has_any_web_entry=1 ;;
      web/*) has_any_web_entry=1 ;;
    esac
  done
  if role_has_control_plane "$check_role" && [ "$has_web_tar" -eq 0 ] && [ "$has_web_dist_entry" -eq 0 ]; then
    die_refuse "control-plane release missing SHA256SUMS coverage for web/dist/* or web.tar.gz"
  fi
  if [ "$has_web_tar" -eq 1 ]; then
    ! path_exists "$release_dir/web" ||
      die_refuse "release with web.tar.gz cannot contain pre-existing web/ directory: $release_dir/web"
    [ "$has_any_web_entry" -eq 0 ] || die_refuse "SHA256SUMS cannot mix web.tar.gz with web/* file entries"
    validate_web_tarball "$release_dir/web.tar.gz"
    return 0
  fi
  ! path_exists "$release_dir/web.tar.gz" || die_refuse "unlisted web.tar.gz present without SHA256SUMS entry"
  path_exists "$release_dir/web" || return 0
  is_real_dir "$release_dir/web" || die_refuse "web must be a regular directory"
  if path_exists "$release_dir/web/dist"; then
    is_real_dir "$release_dir/web/dist" || die_refuse "web/dist must be a regular directory"
  fi
  local wf wrel
  while IFS= read -r -d '' wf; do
    is_reg_file "$wf" || die_refuse "non-regular or symlink entry rejected inside web/: $wf"
    wrel=${wf#"$release_dir/"}
    [ -n "${seen_paths[$wrel]+x}" ] || die_refuse "unverified file inside web/ missing from SHA256SUMS: $wrel"
  done < <(find "$release_dir/web" ! -type d -print0)
  if [ -n "$(find "$release_dir/web" -perm /6000 -print -quit 2>/dev/null)" ]; then
    die_refuse "setuid/setgid permissions rejected inside $release_dir/web"
  fi
}

prepare_web_assets() {
  local tag=$1 release_dir="$rsi_dir/releases/$1"
  if [ -f "$release_dir/web.tar.gz" ]; then
    command -v tar >/dev/null 2>&1 || die_refuse "required tool not found in PATH: tar"
    local extract_tmp="$rsi_dir/.web-extract-${tag}.$$"
    rm_tree "$extract_tmp"
    mkdir -m 0755 -p "$extract_tmp"
    if ! tar --no-same-owner --no-same-permissions -xzf "$release_dir/web.tar.gz" -C "$extract_tmp"; then
      rm_tree "$extract_tmp"
      die_refuse "failed to extract $release_dir/web.tar.gz"
    fi
    chmod -R u-s,g-s "$extract_tmp" 2>/dev/null || true
    if [ -n "$(find "$extract_tmp" \( -type l -o \( ! -type f ! -type d \) -o \( -type f -links +1 \) -o -perm /6000 \) -print -quit 2>/dev/null)" ]; then
      rm_tree "$extract_tmp"
      die_refuse "extracted web.tar.gz failed post-extract symlink/link/mode validation"
    fi
    chmod -R u+rwX,go+rX,go-w "$extract_tmp"
    local top_count=0 single_child="" child payload_dir=$extract_tmp
    shopt -s nullglob dotglob
    for child in "$extract_tmp"/*; do top_count=$((top_count + 1)); single_child=$child; done
    shopt -u nullglob dotglob
    if [ "$top_count" -eq 1 ] && [ -d "$single_child" ] && [ "$(basename -- "$single_child")" = "dist" ]; then
      payload_dir=$single_child
    fi
    mkdir -m 0755 -p "$rsi_dir/web-extracted"
    local dest="$rsi_dir/web-extracted/$tag" prev_dest="$rsi_dir/web-extracted/.${tag}.old.$$"
    rm_tree "$prev_dest"
    if path_exists "$dest"; then mv -Tf -- "$dest" "$prev_dest" 2>/dev/null || mv -- "$dest" "$prev_dest"; fi
    mv -T -- "$payload_dir" "$dest"
    chmod -R u-s,g-s,u+rwX,go+rX,go-w "$dest"
    rm_tree "$extract_tmp" "$prev_dest" || true
  elif [ -d "$release_dir/web" ]; then
    chmod -R u-s,g-s,u+rwX,go+rX,go-w "$release_dir/web"
  fi
}

list_verified_release_bins() {
  local release_dir=$1 rel
  local -A listed_bins=()
  while IFS= read -r rel; do
    case "$rel" in "" | . | .. | */* | SHA256SUMS | web.tar.gz | .*) continue ;; esac
    if [ -z "${listed_bins[$rel]+x}" ] && is_reg_file "$release_dir/$rel" && [ -x "$release_dir/$rel" ]; then
      listed_bins["$rel"]=1
      printf '%s\n' "$rel"
    fi
  done < <(parse_sums_rel_paths "$release_dir/SHA256SUMS")
}

activate_release_links() {
  local tag=$1 update_previous=${2:-1} release_dir="$rsi_dir/releases/$1" verified_bins cur_tag f base
  [ -d "$release_dir" ] || return 1
  verified_bins=$(list_verified_release_bins "$release_dir") || return 1
  if [ "$update_previous" -eq 1 ]; then
    cur_tag=$(link_release_tag "$rsi_dir/current")
    if [ -n "$cur_tag" ] && [ "$cur_tag" != "$tag" ] && [ -d "$rsi_dir/releases/$cur_tag" ]; then
      atomic_symlink "releases/$cur_tag" "$rsi_dir/previous"
    fi
  fi
  atomic_symlink "releases/$tag" "$rsi_dir/current"
  mkdir -p "$rsi_dir/bin"
  local -A release_bins=()
  while IFS= read -r base; do
    [ -n "$base" ] || continue
    release_bins["$base"]=1
    atomic_symlink "../current/$base" "$rsi_dir/bin/$base"
  done <<<"$verified_bins"
  shopt -s nullglob
  for f in "$rsi_dir/bin"/*; do
    base=$(basename -- "$f")
    if [ -L "$f" ] && [ -z "${release_bins[$base]+x}" ]; then
      case "$(readlink -- "$f" || true)" in "../current/$base") rm -f -- "$f" ;; esac
    fi
  done
  shopt -u nullglob
  if [ ! -L "$rsi_dir/web" ] && [ -e "$rsi_dir/web" ]; then
    chmod -R u+rwX "$rsi_dir/web" 2>/dev/null || true
    rm_tree "$rsi_dir/web.pre-symlink"
    mv -- "$rsi_dir/web" "$rsi_dir/web.pre-symlink"
  fi
  if [ -f "$release_dir/web.tar.gz" ] && [ -d "$rsi_dir/web-extracted/$tag" ]; then
    atomic_symlink "web-extracted/$tag" "$rsi_dir/web"
  elif [ -d "$release_dir/web/dist" ]; then
    atomic_symlink "current/web/dist" "$rsi_dir/web"
  elif [ -d "$release_dir/web" ]; then
    atomic_symlink "current/web" "$rsi_dir/web"
  fi
}

file_mtime_epoch() { stat -c %Y -- "$1" 2>/dev/null || stat -f %m -- "$1" 2>/dev/null || printf '0'; }

prune_unretained_subdir() {
  local subdir=$1 out_var=$2 sub_real entry base entry_real
  is_real_dir "$subdir" || return 0
  sub_real=$(readlink -f -- "$subdir") || return 0
  shopt -s nullglob dotglob
  for entry in "$subdir"/*; do
    base=$(basename -- "$entry")
    case "$base" in . | .. | .*) continue ;; esac
    is_real_dir "$entry" && validate_release_tag "$base" && [ -z "${retained[$base]+x}" ] || continue
    entry_real=$(readlink -f -- "$entry") || continue
    if [ "$entry_real" = "$sub_real/$base" ] && rm_tree "$entry" && [ -n "$out_var" ]; then
      local -n _su_pruned_ref=$out_var
      _su_pruned_ref+=("$base")
    fi
  done
  shopt -u nullglob dotglob
}

prune_old_releases() {
  local keep_releases=3 pre_retention_secs=1209600 releases_dir="$rsi_dir/releases"
  is_real_dir "$releases_dir" || return 0
  local -A retained=()
  local tag cur_s prev_s state_file="$rsi_dir/upgrade-state.json" state_tags=""
  cur_s=$(link_release_tag "$rsi_dir/current")
  prev_s=$(link_release_tag "$rsi_dir/previous")
  for tag in "$cur_s" "$prev_s" "${1-}" "${2-}"; do
    if [ -n "$tag" ] && validate_release_tag "$tag"; then retained["$tag"]=1; fi
  done
  if [ -e "$state_file" ]; then
    if ! state_tags=$(jq -r '.current_version // empty, .previous_version // empty, .target_version // empty' "$state_file" 2>/dev/null); then
      warn "unreadable upgrade-state.json; skipping post-upgrade release prune"
      return 0
    fi
    while IFS= read -r tag; do
      if [ -n "$tag" ] && validate_release_tag "$tag"; then retained["$tag"]=1; fi
    done <<<"$state_tags"
  fi
  local now_ep entry base mt sorted_lines idx=0
  now_ep=$(now_epoch)
  local -a rows=() pruned_tags=()
  shopt -s nullglob dotglob
  for entry in "$releases_dir"/*; do
    base=$(basename -- "$entry")
    case "$base" in . | .. | .*) continue ;; esac
    is_real_dir "$entry" && validate_release_tag "$base" || continue
    mt=$(file_mtime_epoch "$entry")
    [[ "$mt" =~ ^[0-9]+$ ]] || mt=0
    rows+=("${mt}"$'\t'"${base}")
  done
  shopt -u nullglob dotglob
  [ "${#rows[@]}" -gt 0 ] || return 0
  sorted_lines=$(printf '%s\n' "${rows[@]}" | LC_ALL=C sort -t$'\t' -k1,1nr -k2,2r)
  while IFS=$'\t' read -r mt base; do
    [ -n "$base" ] || continue
    if [ "$idx" -lt "$keep_releases" ] || { [[ "$base" == pre-upgrade-* ]] && [ $((now_ep - mt)) -le "$pre_retention_secs" ]; }; then
      retained["$base"]=1
    fi
    idx=$((idx + 1))
  done <<<"$sorted_lines"
  prune_unretained_subdir "$releases_dir" pruned_tags
  prune_unretained_subdir "$rsi_dir/web-extracted" ""
  [ "${#pruned_tags[@]}" -eq 0 ] || say "pruned ${#pruned_tags[@]} old release(s): ${pruned_tags[*]}"
}

bootstrap_legacy_live_release() {
  local -n _su_snap_ref=$1
  if [ -e "$rsi_dir/current" ] && [ ! -L "$rsi_dir/current" ]; then
    die_refuse "$rsi_dir/current exists and is not a symlink"
  fi
  local need_adopt=0 cur_is_link=0
  if [ ! -L "$rsi_dir/current" ]; then need_adopt=1
  else
    cur_is_link=1
    if is_reg_file "$rsi_dir/bin/spawn"; then need_adopt=1; fi
  fi
  [ "$need_adopt" -eq 1 ] || return 0
  local -a live_bins=()
  local f base has_live_web=0
  if [ -d "$rsi_dir/bin" ]; then
    shopt -s nullglob
    for f in "$rsi_dir/bin"/*; do
      base=$(basename -- "$f")
      case "$base" in *.staged | *.prev | *.tmp.* | .*) continue ;; esac
      if [ -f "$f" ] && [ -x "$f" ] && { [ "$cur_is_link" -eq 1 ] || [ ! -L "$f" ]; }; then live_bins+=("$f"); fi
    done
    shopt -u nullglob
  fi
  if [ -d "$rsi_dir/web" ] && { [ "$cur_is_link" -eq 1 ] || [ ! -L "$rsi_dir/web" ]; }; then has_live_web=1; fi
  [ "${#live_bins[@]}" -gt 0 ] || [ "$has_live_web" -eq 1 ] || return 0
  [ "${#live_bins[@]}" -gt 0 ] || die_refuse "cannot snapshot legacy layout without executable binaries under $rsi_dir/bin"

  local stamp base_tag snap_tag seq=0 snap_tmp
  stamp=$(compact_utc_from_epoch "$(now_epoch)")
  base_tag="pre-upgrade-${stamp}" snap_tag=$base_tag
  while [ -e "$rsi_dir/releases/$snap_tag" ]; do seq=$((seq + 1)); snap_tag="${base_tag}-${seq}"; done
  mkdir -p "$rsi_dir/releases"
  snap_tmp="$rsi_dir/releases/.${snap_tag}.tmp.$$"
  rm_tree "$snap_tmp"
  mkdir -m 0755 -p "$snap_tmp"
  for f in "${live_bins[@]}"; do
    base=$(basename -- "$f")
    cp -pL -- "$f" "$snap_tmp/$base"
    chmod 0755 "$snap_tmp/$base"
  done
  if [ "$has_live_web" -eq 1 ]; then
    mkdir -m 0755 -p "$snap_tmp/web"
    cp -aL -- "$rsi_dir/web" "$snap_tmp/web/dist"
    chmod -R u-s,g-s,u+rwX,go+rX,go-w "$snap_tmp/web"
  fi
  if ! (cd "$snap_tmp" && find . -type f ! -name 'SHA256SUMS' | sed 's#^\./##' | LC_ALL=C sort | xargs -r sha256sum >SHA256SUMS); then
    rm_tree "$snap_tmp"
    die_refuse "failed to generate SHA256SUMS for legacy snapshot $snap_tag"
  fi
  mv -T -- "$snap_tmp" "$rsi_dir/releases/$snap_tag"
  atomic_symlink "releases/$snap_tag" "$rsi_dir/current"
  say "adopted existing non-symlink live layout into releases/$snap_tag"
  _su_snap_ref=$snap_tag
}

json_array_from_args() { if [ "$#" -eq 0 ]; then printf '[]'; else printf '%s\n' "$@" | jq -R . | jq -s .; fi; }

write_upgrade_state() {
  local status=$1 role_val=$2 cur_ver=$3 prev_ver=$4 started_iso=$5 started_ep=$6
  local watch_until=$7 consec_fail=$8 rb_from=$9 reason_raw=${10} now_ep now_iso clean_reason units_json tmp
  now_ep=$(now_epoch)
  now_iso=$(iso_from_epoch "$now_ep")
  clean_reason=$(sanitize_text "$reason_raw")
  units_json=$(json_array_from_args ${STATE_UNITS[@]+"${STATE_UNITS[@]}"})
  current_update_id
  tmp="$rsi_dir/.upgrade-state.json.tmp.$$"
  jq -n \
    --argjson schema_version 1 --arg update_id "$update_id" --arg status "$status" \
    --arg role "$role_val" --arg current_version "$cur_ver" --arg previous_version "$prev_ver" \
    --arg started_at "$started_iso" --argjson started_at_epoch "$started_ep" \
    --arg updated_at "$now_iso" --argjson updated_at_epoch "$now_ep" \
    --argjson watch_window_until "$watch_until" --argjson consecutive_failures "$consec_fail" \
    --arg rolled_back_from "$rb_from" --argjson units "$units_json" --arg reason "$clean_reason" \
    '{schema_version:$schema_version,update_id:$update_id,status:$status,role:$role,
      current_version:$current_version,previous_version:$previous_version,
      started_at:$started_at,started_at_epoch:$started_at_epoch,
      updated_at:$updated_at,updated_at_epoch:$updated_at_epoch,
      watch_window_until:$watch_window_until,consecutive_failures:$consecutive_failures,
      rolled_back_from:$rolled_back_from,units:$units,reason:$reason}' >"$tmp"
  chmod 0644 "$tmp"
  mv -f -- "$tmp" "$rsi_dir/upgrade-state.json"
}

append_upgrade_audit() {
  local now_ep now_iso clean_reason
  now_ep=$(now_epoch)
  now_iso=$(iso_from_epoch "$now_ep")
  clean_reason=$(sanitize_text "$6")
  current_update_id
  jq -cn \
    --arg update_id "$update_id" --arg timestamp "$now_iso" --argjson timestamp_epoch "$now_ep" \
    --arg actor "$1" --arg event "$2" --arg role "$3" \
    --arg from_version "$4" --arg to_version "$5" --arg reason "$clean_reason" \
    '{update_id:$update_id,timestamp:$timestamp,timestamp_epoch:$timestamp_epoch,actor:$actor,
      event:$event,role:$role,from_version:$from_version,to_version:$to_version,reason:$reason}' \
    >>"$rsi_dir/upgrade-audit.jsonl"
}

current_update_id() {
  [ -z "$update_id" ] || return 0
  update_id=$(jq -r '.update_id // empty' "$rsi_dir/upgrade-state.json" 2>/dev/null) || update_id=""
}
new_update_id() {
  printf 'upd-%s-%s\n' "$(compact_utc_from_epoch "$(now_epoch)")" "$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')"
}

self_cgroup_path() {
  local line path=""
  [ -r /proc/self/cgroup ] || return 0
  while IFS= read -r line; do
    case $line in 0::* | *:name=systemd:*) path=${line#*:*:} ;; esac
  done </proc/self/cgroup
  printf '%s\n' "$path"
}

self_hosting_unit() {
  local self_cg unit cg
  self_cg=$(self_cgroup_path)
  [ -n "$self_cg" ] || return 1
  for unit in "$@"; do
    cg=$(sysctl_prop ControlGroup "$unit")
    if [ -n "$cg" ] && { [ "$self_cg" = "$cg" ] || [ "${self_cg#"$cg"/}" != "$self_cg" ]; }; then
      printf '%s\n' "$unit"
      return 0
    fi
  done
  return 1
}

handoff_if_self_hosted() {
  local -a candidates=() run_arr=() env_args=() names=()
  while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do candidates+=("$1"); shift; done
  shift
  local host_unit transient log_dir name
  host_unit=$(self_hosting_unit ${candidates[@]+"${candidates[@]}"}) || return 0
  transient="spawn-self-upgrade-$update_id"
  log_dir="$rsi_dir/upgrade-logs"
  mkdir -p -- "$log_dir"
  split_cmd_array "$systemd_run_cmd" run_arr
  mapfile -t names < <(compgen -e | grep '^SPAWN_' || true)
  for name in HOME PATH TMPDIR XDG_CONFIG_HOME XDG_RUNTIME_DIR ${names[@]+"${names[@]}"}; do
    [ -z "${!name+x}" ] || env_args+=("--setenv=$name")
  done
  say "impact: running inside $host_unit, which this run restarts: handing off to transient unit $transient (log: $log_dir/$update_id.log)"
  exec "${run_arr[@]}" --collect --wait --quiet --unit "$transient" \
    -p "StandardOutput=append:$log_dir/$update_id.log" -p "StandardError=append:$log_dir/$update_id.log" \
    ${env_args[@]+"${env_args[@]}"} -- bash "$(readlink -f -- "${BASH_SOURCE[0]}")" "$@" --update-id "$update_id"
}

canonical_unit_name() {
  case $1 in
    *.service | *.socket | *.path | *.timer | *.target | *.mount | *.automount | *.swap | *.slice | *.scope | *.device)
      printf '%s\n' "$1" ;;
    *) printf '%s.service\n' "$1" ;;
  esac
}

resolve_units_for_role() {
  local target_role=$1 mode=${3:-active} csv item
  local -n _su_units_ref=$2
  local -a raw_units=() resolved=()
  if [ "$units_set" -eq 1 ]; then csv=$units_csv
  elif [ "$target_role" = "control-plane" ]; then csv=$control_units_default
  elif [ "$target_role" = "unified" ]; then csv=$unified_units_default
  else csv=$worker_units_default
  fi
  IFS=',' read -r -a raw_units <<<"$csv"
  for item in "${raw_units[@]}"; do
    item=${item#"${item%%[![:space:]]*}"}
    item=${item%"${item##*[![:space:]]}"}
    [ -n "$item" ] || continue
    item=$(canonical_unit_name "$item")
    ! unit_list_has "$item" ${resolved[@]+"${resolved[@]}"} || continue
    if [ "$mode" = "active" ]; then
      run_sysctl is-active --quiet "$item" 2>/dev/null || unit_needs_recovery "$target_role" "$item" || continue
    elif [ "$units_set" -eq 0 ]; then
      [ "$(sysctl_prop LoadState "$item")" != "not-found" ] || continue
    fi
    resolved+=("$item")
  done
  _su_units_ref=(${resolved[@]+"${resolved[@]}"})
}

assert_units_db_blind() {
  [ "$db_blind" -eq 1 ] || return 0
  if role_has_control_plane "$role" && [ "$skip_init_db" -eq 0 ]; then
    die_refuse "--db-blind refuses $role upgrade unless --skip-init-db is set"
  fi
  local unit exec_pre frag_path dropins path file_lines
  for unit in "$@"; do
    exec_pre=$(run_sysctl show -p ExecStartPre --value "$unit" 2>/dev/null) ||
      die_refuse "--db-blind failed to inspect ExecStartPre for $unit"
    frag_path=$(sysctl_prop FragmentPath "$unit")
    dropins=$(sysctl_prop DropInPaths "$unit")
    file_lines=""
    for path in $frag_path $dropins; do
      if [ -n "$path" ] && [ -f "$path" ]; then
        file_lines+=$'\n'$(grep -E '^[[:space:]]*ExecStartPre[[:space:]]*=' "$path" 2>/dev/null || true)
      fi
    done
    if printf '%s\n%s\n' "$exec_pre" "$file_lines" | grep -Eq '(^|[^A-Za-z0-9_-])init-db([^A-Za-z0-9_-]|$)'; then
      die_refuse "--db-blind refuses $unit: ExecStartPre invokes init-db"
    fi
  done
}

unit_is_cleanly_stopped() {
  [ "$(sysctl_prop ActiveState "$1")" = "inactive" ] &&
    [ "$(sysctl_prop SubState "$1")" = "dead" ] &&
    [ "$(sysctl_prop Result "$1")" = "success" ]
}

rollback_stopped_file() { printf '%s/rollback-stopped-units\n' "$rsi_dir"; }

read_rollback_stopped_entries() {
  local -n _su_entries_ref=$1
  local f r st u extra e
  local -a found=() kept=()
  f=$(rollback_stopped_file)
  if [ -f "$f" ]; then
    while IFS=' ' read -r r st u extra || [ -n "$r" ]; do
      case $r in control-plane | worker-node | unified) ;; *) continue ;; esac
      case $st in stopping | stopped | restarted) ;; *) continue ;; esac
      [ -n "$u" ] && [ -z "$extra" ] || continue
      u=$(canonical_unit_name "$u")
      kept=()
      for e in ${found[@]+"${found[@]}"}; do [ "${e%% *} ${e##* }" = "$r $u" ] || kept+=("$e"); done
      found=(${kept[@]+"${kept[@]}"} "$r $st $u")
    done <"$f"
  fi
  _su_entries_ref=(${found[@]+"${found[@]}"})
}

write_rollback_stopped_entries() {
  local f tmp
  f=$(rollback_stopped_file)
  if [ "$#" -eq 0 ]; then rm -f -- "$f"; return; fi
  tmp=$(mktemp "$rsi_dir/.rollback-stopped-units.XXXXXX") || return 1
  if ! printf '%s\n' "$@" >"$tmp" || ! chmod 0644 "$tmp" || ! mv -f -- "$tmp" "$f"; then
    rm -f -- "$tmp"
    return 1
  fi
}

rollback_stopped_state() {
  local e u
  local -a entries=()
  u=$(canonical_unit_name "$2")
  read_rollback_stopped_entries entries
  for e in ${entries[@]+"${entries[@]}"}; do
    if [ "${e%% *} ${e##* }" = "$1 $u" ]; then e=${e#* }; printf '%s\n' "${e%% *}"; return 0; fi
  done
  return 1
}

set_rollback_stopped_state() {
  local e u
  local -a entries=() kept=()
  u=$(canonical_unit_name "$2")
  read_rollback_stopped_entries entries
  for e in ${entries[@]+"${entries[@]}"}; do [ "${e%% *} ${e##* }" = "$1 $u" ] || kept+=("$e"); done
  write_rollback_stopped_entries ${kept[@]+"${kept[@]}"} "$1 $3 $u"
}

unmark_rollback_stopped_units() {
  local target_role=$1 e u
  shift
  local -a entries=() kept=() drop=()
  for u in "$@"; do drop+=("$(canonical_unit_name "$u")"); done
  read_rollback_stopped_entries entries
  [ "${#entries[@]}" -gt 0 ] || return 0
  for e in "${entries[@]}"; do
    if [ "${e%% *}" = "$target_role" ] && unit_list_has "${e##* }" ${drop[@]+"${drop[@]}"}; then continue; fi
    kept+=("$e")
  done
  [ "${#kept[@]}" -ne "${#entries[@]}" ] || return 0
  write_rollback_stopped_entries ${kept[@]+"${kept[@]}"}
}

unit_run_state() {
  case $(sysctl_prop ActiveState "$1") in
    active | activating | reloading) echo runs ;;
    "") echo unknown ;;
    *) echo down ;;
  esac
}
unit_runs() { [ "$(unit_run_state "$1")" = runs ]; }
unit_recorded_down() { case $(rollback_stopped_state "$1" "$2") in stopped | stopping) return 0 ;; *) return 1 ;; esac; }
unit_needs_recovery() {
  unit_recorded_down "$1" "$2" && return 0
  [ "$(rollback_stopped_state "$1" "$2")" = restarted ] && ! unit_is_cleanly_stopped "$2"
}

settle_rollback_stopped_units() {
  local e u
  local -a entries=() kept=()
  read_rollback_stopped_entries entries
  [ "${#entries[@]}" -gt 0 ] || return 0
  for e in "${entries[@]}"; do
    u=${e##* }
    if [ "$e" = "$1 restarted $u" ] && unit_is_cleanly_stopped "$u"; then
      say "rollback-stopped-units: $u was restarted after a rollback stopped it, and stopped cleanly since; left stopped as its owner's stop"
      continue
    elif [ "$e" = "$1 stopping $u" ] && unit_runs "$u"; then
      say "rollback-stopped-units: $u runs; the rollback's stop of it never took effect"
      continue
    elif [ "$e" = "$1 stopped $u" ] && unit_runs "$u"; then
      say "rollback-stopped-units: $u runs again since a rollback stopped it; recorded restarted, an ordinary unit"
      kept+=("$1 restarted $u")
      continue
    fi
    kept+=("$e")
  done
  [ "${kept[*]-}" != "${entries[*]}" ] || return 0
  write_rollback_stopped_entries ${kept[@]+"${kept[@]}"}
}

add_rollback_stopped_units() {
  local target_role=$1 e u
  local -n _su_add_ref=$2
  local -a entries=()
  read_rollback_stopped_entries entries
  for e in ${entries[@]+"${entries[@]}"}; do
    u=${e##* }
    unit_list_has "$u" ${_su_add_ref[@]+"${_su_add_ref[@]}"} && continue
    if unit_needs_recovery "$target_role" "$u"; then _su_add_ref+=("$u"); fi
  done
}

filter_out_cleanly_stopped_units() {
  local target_role=$1 u
  local -n _su_filt_ref=$2
  local -a kept=()
  for u in ${_su_filt_ref[@]+"${_su_filt_ref[@]}"}; do
    if unit_recorded_down "$target_role" "$u" || ! unit_is_cleanly_stopped "$u"; then kept+=("$u"); fi
  done
  _su_filt_ref=(${kept[@]+"${kept[@]}"})
}

stop_unit_tracked() {
  local target_role=$1 unit=$2 prev_line ran_before after
  shift 2
  prev_line=$(rollback_stopped_state "$target_role" "$unit") || prev_line=""
  ran_before=$(unit_run_state "$unit")
  set_rollback_stopped_state "$target_role" "$unit" stopping || {
    LAST_PROBE_REASON="cannot record $unit in $(rollback_stopped_file)"; return 1
  }
  if ! run_without_lock_fd run_sysctl stop "$@"; then
    LAST_PROBE_REASON="systemctl stop $* failed"
    after=unknown
    [ "$ran_before" = down ] || after=$(unit_run_state "$unit")
    if [ "$ran_before" = down ] || [ "$after" = runs ]; then
      if [ -n "$prev_line" ]; then set_rollback_stopped_state "$target_role" "$unit" "$prev_line"
      else unmark_rollback_stopped_units "$target_role" "$unit"
      fi || LAST_PROBE_REASON+="; cannot update $(rollback_stopped_file)"
    elif [ "$ran_before" = runs ] && [ "$after" = down ]; then
      set_rollback_stopped_state "$target_role" "$unit" stopped ||
        LAST_PROBE_REASON+="; cannot update $(rollback_stopped_file)"
    fi
    return 1
  fi
  set_rollback_stopped_state "$target_role" "$unit" stopped || {
    LAST_PROBE_REASON="cannot record $unit in $(rollback_stopped_file)"; return 1
  }
}

restart_one_unit() {
  local target_role=$1 unit=$2
  if ! run_without_lock_fd run_sysctl restart --job-mode=ignore-requirements "$unit"; then
    LAST_PROBE_REASON="systemctl restart $unit failed"
    return 1
  fi
  if rollback_stopped_state "$target_role" "$unit" >/dev/null &&
     ! set_rollback_stopped_state "$target_role" "$unit" restarted; then
    LAST_PROBE_REASON="cannot update $(rollback_stopped_file)"
    return 1
  fi
}

restart_units() {
  local target_role=$1 unit
  shift
  for unit in "$@"; do restart_one_unit "$target_role" "$unit" || return 1; done
}

socket_unit_for_service() {
  case $1 in
    spawn-serve.service | spawn-serve) printf 'spawn-serve.socket\n' ;;
    spawn-node-gateway.service | spawn-node-gateway) printf 'spawn-node-gateway.socket\n' ;;
    spawn-core.service | spawn-core) printf 'spawn-core.socket\n' ;;
    *) return 1 ;;
  esac
}
path_unit_for_service() {
  case $1 in spawn-node-gateway.service | spawn-node-gateway) printf 'spawn-node-gateway.path\n' ;; *) return 1 ;; esac
}

unit_installed_state() {
  local load active
  load=$(run_sysctl show -p LoadState --value "$1" 2>/dev/null) || return 2
  case $load in
    loaded) ;;
    not-found | masked) return 1 ;;
    *) return 2 ;;
  esac
  active=$(run_sysctl show -p ActiveState --value "$1" 2>/dev/null) && [ -n "$active" ] || return 2
  printf '%s\n' "$active"
}

rollback_stop_and_restart_units() {
  local prev_tag=$1 target_role=$2 unit sock path state stop_sock stop_path rc
  shift 2
  local -a stop=()
  for unit in "$@"; do
    stop=() stop_sock=0 stop_path=0
    if sock=$(socket_unit_for_service "$unit"); then
      rc=0
      state=$(unit_installed_state "$sock") || rc=$?
      if [ "$rc" -ge 2 ]; then
        LAST_PROBE_REASON="cannot inspect $sock (systemctl show LoadState/ActiveState failed); $unit not restarted"
        return 1
      fi
      if [ "$rc" -eq 0 ]; then
        [ "$state" = inactive ] || stop_sock=1
        if path=$(path_unit_for_service "$unit"); then
          rc=0
          state=$(unit_installed_state "$path") || rc=$?
          if [ "$rc" -ge 2 ]; then
            LAST_PROBE_REASON="cannot inspect $path (systemctl show LoadState/ActiveState failed); $unit not restarted"
            return 1
          fi
          [ "$rc" -ne 0 ] || [ "$state" = inactive ] || stop_path=1
        fi
        if [ "$stop_sock" = 1 ] || [ "$stop_path" = 1 ]; then
          [ "$stop_path" = 0 ] || stop=("$path")
          stop+=("$sock" "$unit")
        fi
      fi
    fi
    if [ "${#stop[@]}" -gt 0 ]; then
      if [ "$stop_path" = 1 ]; then
        warn "rollback: stopping $path and $sock with $unit so $prev_tag can bind its listener itself; \
both stay stopped: a credential written while $path watches, a plain restart of $unit (Wants=$sock) or a reboot \
starts $sock again, which a release older than socket activation cannot share: mask $sock until a release that \
takes the socket is back, then start $path again (deploy/systemd/README.md, \"Socket activation\"), or hand $sock \
the port again now if $prev_tag takes it"
      else
        warn "rollback: stopping $sock with $unit so $prev_tag can bind its listener itself; \
$sock stays stopped, but a plain restart of $unit (Wants=$sock) or a reboot starts it again, which a release older \
than socket activation cannot share: mask it until a release that takes the socket is back \
(deploy/systemd/README.md, \"Socket activation\"), or hand it the port again now if $prev_tag takes it"
      fi
      stop_unit_tracked "$target_role" "$unit" "${stop[@]}" || return 1
    fi
    restart_one_unit "$target_role" "$unit" || return 1
  done
}

unit_is_healthy() {
  local unit=$1 val
  run_sysctl is-active --quiet "$unit" || { LAST_PROBE_REASON="unit $unit is not active"; return 1; }
  val=$(sysctl_prop ActiveState "$unit")
  [ "$val" = "active" ] || { LAST_PROBE_REASON="unit $unit ActiveState=${val:-unknown} (expected active)"; return 1; }
  val=$(sysctl_prop SubState "$unit")
  [ "$val" = "running" ] || { LAST_PROBE_REASON="unit $unit SubState=${val:-unknown} (expected running)"; return 1; }
  val=$(sysctl_prop NRestarts "$unit")
  [[ "$val" =~ ^[0-9]+$ ]] && [ "$val" -eq 0 ] || {
    LAST_PROBE_REASON="unit $unit NRestarts=${val:-unknown} (expected 0)"; return 1
  }
}

http_probe() {
  local label=$1 url=$2 expect_csv=$3 code
  [ "$url" != "off" ] && [ -n "$url" ] || return 0
  if ! code=$(run_curl -sS -o /dev/null -w '%{http_code}' \
    --connect-timeout "$probe_timeout" --max-time "$probe_timeout" "$url" 2>/dev/null); then
    LAST_PROBE_REASON="$label HTTP probe failed at $url"
    return 1
  fi
  if [[ ",$expect_csv," != *",$code,"* ]]; then
    LAST_PROBE_REASON="$label returned HTTP $code at $url (expected one of $expect_csv)"
    return 1
  fi
}

load_serve_token() {
  local tok="" line="" f=${serve_token_file:-}
  if [ -n "${serve_token:-}" ]; then
    printf '%s' "$serve_token" # credential-print: ok captured by feature_http_get command substitution and sent via curl -K - stdin, never logged
    return 0
  fi
  [ -n "$f" ] && is_reg_file "$f" || return 0
  line=$(grep -E '^[[:space:]]*(export[[:space:]]+)?SPAWN_SERVE_TOKEN[[:space:]]*=' "$f" 2>/dev/null | tail -n 1 || true)
  if [ -n "$line" ]; then
    tok=${line#*=}
    tok=${tok%$'\r'}
    tok=${tok#"${tok%%[![:space:]]*}"}
    tok=${tok%"${tok##*[![:space:]]}"}
    case "$tok" in
      \"*\") tok=${tok#\"}; tok=${tok%\"} ;;
      \'*\') tok=${tok#\'}; tok=${tok%\'} ;;
    esac
  else
    tok=$(tr -d '\r\n' <"$f")
  fi
  printf '%s' "$tok"
}

feature_contract_enabled() {
  [ "${verify_feature_contract:-0}" = "1" ] || [ -n "${serve_token_file:-}" ] || [ -n "${serve_token:-}" ]
}

read_feature_landings_head() {
  local f="$rsi_dir/releases/$1/feature-landings.json" head
  validate_release_tag "$1" && is_reg_file "$f" && [ -s "$f" ] || return 1
  head=$(jq -r '.head // empty' "$f" 2>/dev/null) || return 1
  [[ "$head" =~ ^[0-9a-f]{40}$ ]] || return 1
  printf '%s' "$head"
}

feature_http_get() {
  local url=$1 body_out=$2 token="" code=""
  local -a args=(-sS --connect-timeout "$probe_timeout" --max-time "$probe_timeout" -o "$body_out" -w '%{http_code}')
  token=$(load_serve_token) || token=""
  if [ -n "$token" ]; then
    code=$(printf 'header = "Authorization: Bearer %s"\n' "$token" | run_curl "${args[@]}" -K - "$url" 2>/dev/null) || return 1
  else
    code=$(run_curl "${args[@]}" "$url" 2>/dev/null) || return 1
  fi
  printf '%s' "$code"
}

probe_truth_status() {
  local url=$1 body_tmp code
  [ -n "$url" ] || return 0
  body_tmp=$(mktemp "${TMPDIR:-/tmp}/spawn-truth-probe.XXXXXX")
  chmod 0600 "$body_tmp"
  if ! code=$(feature_http_get "$url" "$body_tmp"); then
    LAST_PROBE_REASON="truth probe transport failed for /api/features/truth"
    rm -f -- "$body_tmp"
    return 1
  fi
  rm -f -- "$body_tmp"
  [ "$code" = "200" ] || { LAST_PROBE_REASON="truth probe returned HTTP $code (expected 200) for /api/features/truth"; return 1; }
}

probe_feature_contract() {
  local expected_head=$1 base=${serve_url%/} body_tmp code release_head head_field snap_head purity_clean
  [[ "$expected_head" =~ ^[0-9a-f]{40}$ ]] || {
    LAST_PROBE_REASON="feature contract: expected head is not 40 lowercase hex"; return 1
  }
  body_tmp=$(mktemp "${TMPDIR:-/tmp}/spawn-feature-contract.XXXXXX")
  chmod 0600 "$body_tmp"
  contract_fail() { LAST_PROBE_REASON="feature contract: $1"; rm -f -- "$body_tmp"; return 1; }

  code=$(feature_http_get "$base/api/features" "$body_tmp") || { contract_fail "GET /api/features transport failed"; return 1; }
  [ "$code" = "200" ] || { contract_fail "GET /api/features returned HTTP $code (expected 200)"; return 1; }
  IFS=$'\t' read -r head_field release_head < <(jq -r '
    if ((.server_build_head | type) == "string" and (.server_build_head | length) > 0)
    then ["server_build_head", .server_build_head]
    elif ((.main_landings.head | type) == "string" and (.main_landings.head | length) > 0)
    then ["main_landings.head", .main_landings.head]
    else ["none", ""] end | @tsv' "$body_tmp" 2>/dev/null) || { head_field="none"; release_head=""; }
  [ -n "$release_head" ] || { contract_fail "/api/features payload has no server_build_head or main_landings.head, or is not valid JSON"; return 1; }
  [ "$release_head" = "$expected_head" ] || { contract_fail "${head_field}=${release_head:0:12} does not match release head ${expected_head:0:12}"; return 1; }
  jq -e '.live_anchor | type == "object"' "$body_tmp" >/dev/null 2>&1 || {
    contract_fail "/api/features live_anchor is missing or not a JSON object"; return 1
  }
  jq -e '(.missions | type == "array") and (.missions | all(.graph.single_truth_counts as $c |
    ($c | type == "object") and (["undefined","unproven","verified","live","unverified_live_drift"] |
      all(. as $k | ($c[$k] | type == "number") and ($c[$k] >= 0) and (($c[$k] | floor) == $c[$k])))))' \
    "$body_tmp" >/dev/null 2>&1 || {
    contract_fail "/api/features mission graph.single_truth_counts is missing or invalid"; return 1
  }
  : >"$body_tmp"
  code=$(feature_http_get "$base/api/features/truth" "$body_tmp") || { contract_fail "GET /api/features/truth transport failed"; return 1; }
  [ "$code" = "200" ] || { contract_fail "GET /api/features/truth returned HTTP $code (expected 200)"; return 1; }
  snap_head=$(jq -r '.snapshot_head // empty' "$body_tmp" 2>/dev/null) || snap_head=""
  purity_clean=$(jq -r '.purity.clean // empty' "$body_tmp" 2>/dev/null) || purity_clean=""
  [ "$snap_head" = "$expected_head" ] || { contract_fail "truth snapshot_head=${snap_head:0:12} does not match release head ${expected_head:0:12}"; return 1; }
  [ "$purity_clean" = "true" ] || { contract_fail "truth purity.clean is not true (got '${purity_clean:-missing}')"; return 1; }
  rm -f -- "$body_tmp"
  say "feature contract verified: /api/features ${head_field} and /api/features/truth snapshot_head are both ${expected_head:0:12}…; purity.clean=true"
}

unit_list_has() { local needle=$1 u; shift; for u in "$@"; do [ "$u" = "$needle" ] && return 0; done; return 1; }

probe_role_health() {
  local target_role=$1 retries=$2 interval=$3
  shift 3
  local -a units=("$@")
  [ "${#units[@]}" -gt 0 ] || return 0
  local attempt ok unit check_serve=0 check_gw=0 contract_tag contract_head
  if role_has_control_plane "$target_role"; then
    if unit_list_has "spawn-serve.service" "${units[@]}"; then check_serve=1; fi
    if unit_list_has "spawn-node-gateway.service" "${units[@]}"; then check_gw=1; fi
  fi
  for ((attempt = 1; attempt <= retries; attempt++)); do
    ok=1 LAST_PROBE_REASON=""
    for unit in "${units[@]}"; do unit_is_healthy "$unit" || { ok=0; break; }; done
    if [ "$ok" -eq 1 ] && role_has_control_plane "$target_role"; then
      if [ "$check_serve" -eq 1 ] && ! http_probe "serve" "$serve_url" "$serve_expect_codes"; then ok=0
      elif [ "$check_gw" -eq 1 ] && ! http_probe "node-gateway" "$gateway_url" "$gateway_expect_codes"; then ok=0
      fi
      if [ "$ok" -eq 1 ] && [ -n "${watchdog_truth_url:-}" ] && ! probe_truth_status "$watchdog_truth_url"; then ok=0; fi
      if [ "$ok" -eq 1 ] && feature_contract_enabled; then
        contract_tag=$(link_release_tag "$rsi_dir/current")
        [ -n "$contract_tag" ] || contract_tag=$version
        contract_head=$(read_feature_landings_head "$contract_tag") || contract_head=""
        if [ -z "$contract_head" ]; then
          LAST_PROBE_REASON="feature contract: cannot read a valid 40-hex .head from $rsi_dir/releases/$contract_tag/feature-landings.json"
          ok=0
        elif ! probe_feature_contract "$contract_head"; then
          ok=0
        fi
      fi
    fi
    if [ "$ok" -eq 1 ] && [ -n "${SPAWN_UPGRADE_HEALTH_CMD:-}" ]; then
      if ! run_without_lock_fd bash -c "$SPAWN_UPGRADE_HEALTH_CMD"; then
        LAST_PROBE_REASON="custom SPAWN_UPGRADE_HEALTH_CMD failed"; ok=0
      fi
    fi
    [ "$ok" -eq 0 ] || return 0
    if [ "$attempt" -lt "$retries" ] && [ "$interval" -gt 0 ]; then sleep "$interval"; fi
  done
  return 1
}

verify_worker_settle() {
  local settle_secs=$1 tick unit
  shift
  local -a units=("$@")
  [ "$settle_secs" -gt 0 ] && [ "${#units[@]}" -gt 0 ] || return 0
  say "verifying worker stability window (${settle_secs}s)"
  for ((tick = 1; tick <= settle_secs; tick++)); do
    sleep 1
    for unit in "${units[@]}"; do
      unit_is_healthy "$unit" || { LAST_PROBE_REASON="worker stability window failed at ${tick}/${settle_secs}s: $LAST_PROBE_REASON"; return 1; }
    done
    if [ -n "${SPAWN_UPGRADE_HEALTH_CMD:-}" ] && ! run_without_lock_fd bash -c "$SPAWN_UPGRADE_HEALTH_CMD"; then
      LAST_PROBE_REASON="worker stability window failed at ${tick}/${settle_secs}s: custom SPAWN_UPGRADE_HEALTH_CMD failed"
      return 1
    fi
  done
}

release_has_verified_feature_snapshots() {
  local release_dir=$1 has_cov=0 has_reg=0 rel
  while IFS= read -r rel; do
    case "$rel" in feature-coverage.json) has_cov=1 ;; registry.json) has_reg=1 ;; esac
  done < <(parse_sums_rel_paths "$release_dir/SHA256SUMS" 1) || return 1
  [ "$has_cov" -eq 1 ] && [ "$has_reg" -eq 1 ] &&
    is_reg_file "$release_dir/feature-coverage.json" && [ -s "$release_dir/feature-coverage.json" ] &&
    is_reg_file "$release_dir/registry.json" && [ -s "$release_dir/registry.json" ]
}

sync_control_plane_feature_snapshot_dropins() {
  local tag=$1 target_role=$2 active_unit_count=${3:-0}
  role_has_control_plane "$target_role" || return 0
  local release_dir="$rsi_dir/releases/$tag" rsi_clean=${rsi_dir%/} dropin_rsi_dir want_dropin=0
  [ -n "$rsi_clean" ] || rsi_clean="/"
  if [ -n "${HOME-}" ] && [ "$rsi_clean" = "${HOME%/}/.local/share/spawn-rsi" ]; then
    dropin_rsi_dir='%h/.local/share/spawn-rsi'
  else
    dropin_rsi_dir=$rsi_clean
  fi
  case "$dropin_rsi_dir" in
    *$'\n'* | *$'\r'*) LAST_PROBE_REASON="invalid newline/CR in rsi_dir for control-plane snapshot drop-in"; return 1 ;;
  esac
  if release_has_verified_feature_snapshots "$release_dir"; then want_dropin=1; fi
  local changed=0 unit dropin_dir dropin_file tmp
  for unit in spawn-serve.service spawn-core.service; do
    dropin_dir="$unit_dir/${unit}.d"
    dropin_file="$dropin_dir/50-feature-coverage-snapshot.conf"
    if [ "$want_dropin" -eq 1 ]; then
      mkdir -p "$dropin_dir" || { LAST_PROBE_REASON="failed to create drop-in dir $dropin_dir"; return 1; }
      tmp="$dropin_dir/.50-feature-coverage-snapshot.conf.tmp.$$"
      if ! {
        printf '# Managed by deploy/self-upgrade.sh (--role %s).\n' "$target_role"
        printf '# Enabled only when verified current/feature-coverage.json and current/registry.json exist.\n'
        printf '[Service]\nEnvironment=SPAWN_FEATURE_COVERAGE_SNAPSHOT=%s/current/feature-coverage.json\n' "$dropin_rsi_dir"
        printf 'Environment=SPAWN_FEATURE_REGISTRY=%s/current/registry.json\n' "$dropin_rsi_dir"
      } >"$tmp"; then
        rm -f -- "$tmp"; LAST_PROBE_REASON="failed to write temp drop-in $tmp"; return 1
      fi
      if ! is_reg_file "$dropin_file" || ! cmp -s "$tmp" "$dropin_file"; then
        { chmod 0644 "$tmp" && mv -f -- "$tmp" "$dropin_file"; } || {
          rm -f -- "$tmp"; LAST_PROBE_REASON="failed to install drop-in $dropin_file"; return 1
        }
        changed=1
      else
        rm -f -- "$tmp"
      fi
    elif path_exists "$dropin_file"; then
      rm -f -- "$dropin_file" || { LAST_PROBE_REASON="failed to remove stale drop-in $dropin_file"; return 1; }
      rmdir -- "$dropin_dir" 2>/dev/null || true
      changed=1
    fi
  done
  if [ "$changed" -eq 1 ]; then
    if [ "$active_unit_count" -gt 0 ]; then
      run_without_lock_fd run_sysctl daemon-reload || { LAST_PROBE_REASON="systemctl daemon-reload failed"; return 1; }
    else
      run_without_lock_fd run_sysctl daemon-reload >/dev/null 2>&1 || true
    fi
  fi
}

perform_rollback() {
  local actor=$1 from_tag=$2 prev_tag=$3 target_role=$4 reason_raw=$5 started_ep started_iso
  shift 5
  local -a units=("$@")
  started_ep=$(now_epoch)
  started_iso=$(iso_from_epoch "$started_ep")
  rollback_fail() {
    write_upgrade_state "rollback_failed" "$target_role" "$1" "$prev_tag" "$started_iso" "$started_ep" 0 0 "$from_tag" "$2"
    append_upgrade_audit "$actor" "rollback_failed" "$target_role" "$from_tag" "$prev_tag" "$3"
    return 1
  }
  if [ -z "$prev_tag" ] || ! validate_release_tag "$prev_tag" || [ ! -d "$rsi_dir/releases/$prev_tag" ]; then
    rollback_fail "$from_tag" "rollback unavailable: missing release '$prev_tag' ($reason_raw)" "$reason_raw"
    return 1
  fi
  warn "rolling back ($actor): $from_tag -> $prev_tag ($reason_raw)"
  if [ -f "$rsi_dir/releases/$prev_tag/web.tar.gz" ] && [ ! -d "$rsi_dir/web-extracted/$prev_tag" ]; then
    if ! (validate_web_tarball "$rsi_dir/releases/$prev_tag/web.tar.gz" && prepare_web_assets "$prev_tag"); then
      rollback_fail "$from_tag" "rollback web restore failed: $reason_raw" "$reason_raw"
      return 1
    fi
  fi
  if ! activate_release_links "$prev_tag" 0; then
    rollback_fail "$from_tag" "rollback link restore failed: $reason_raw" "$reason_raw"
    return 1
  fi
  atomic_symlink "releases/$prev_tag" "$rsi_dir/previous"
  settle_rollback_stopped_units "$target_role" || warn "could not update $(rollback_stopped_file)"
  local -a rollback_units=(${units[@]+"${units[@]}"})
  filter_out_cleanly_stopped_units "$target_role" rollback_units
  if ! sync_control_plane_feature_snapshot_dropins "$prev_tag" "$target_role" "${#rollback_units[@]}" ||
     ! rollback_stop_and_restart_units "$prev_tag" "$target_role" ${rollback_units[@]+"${rollback_units[@]}"} ||
     ! probe_role_health "$target_role" "$probe_retries" "$probe_interval" ${rollback_units[@]+"${rollback_units[@]}"}; then
    local full_reason="$reason_raw; rollback recovery failed: ${LAST_PROBE_REASON:-restart error}"
    warn "rollback recovery failed ($actor): $full_reason"
    rollback_fail "$prev_tag" "$full_reason" "$full_reason"
    return 1
  fi
  unmark_rollback_stopped_units "$target_role" ${rollback_units[@]+"${rollback_units[@]}"} ||
    warn "could not update $(rollback_stopped_file)"
  write_upgrade_state "rolled_back" "$target_role" "$prev_tag" "$prev_tag" "$started_iso" "$started_ep" 0 0 "$from_tag" "$reason_raw"
  append_upgrade_audit "$actor" "rolled_back" "$target_role" "$from_tag" "$prev_tag" "$reason_raw"
  say "rolled back cleanly to $prev_tag"
  if role_has_control_plane "$target_role"; then
    record_control_plane_deploy_finished "$prev_tag" "rollback $from_tag -> $prev_tag" || true
  fi
}

run_pre_backup() {
  [ "$skip_backup" -eq 0 ] || return 0
  if [ -n "$pre_backup_cmd" ]; then
    say "running pre-upgrade backup hook"
    run_without_lock_fd_redacted all bash -c "$pre_backup_cmd" || die_refuse "pre-upgrade backup command failed"
  elif [ -n "$backup_unit" ]; then
    say "starting pre-upgrade backup unit $backup_unit"
    run_without_lock_fd_redacted all run_sysctl start "$backup_unit" || die_refuse "pre-upgrade backup unit $backup_unit failed"
  fi
}

drain_worker_before_switch() {
  [ "$skip_drain" -eq 0 ] || return 0
  if [ "${SPAWN_UPGRADE_DRAIN_ALWAYS:-0}" != "1" ] && ! run_sysctl is-active --quiet spawn-integrate.service; then
    return 0
  fi
  say "draining spawn-integrate before switch (timeout=${drain_timeout}s; spawn-hc trees stay untouched)"
  if [ -n "${SPAWN_UPGRADE_DRAIN_CMD:-}" ]; then
    run_without_lock_fd_redacted all timeout --kill-after=30 "$drain_timeout" bash -c "$SPAWN_UPGRADE_DRAIN_CMD" ||
      die_refuse "worker epoch drain hook failed"
  elif [ -x "$rsi_dir/bin/spawn" ]; then
    run_without_lock_fd_redacted all timeout --kill-after=30 "$drain_timeout" "$rsi_dir/bin/spawn" integrate --drain ||
      die_refuse "spawn integrate --drain failed or timed out"
  else
    die_refuse "spawn-integrate is active but no executable $rsi_dir/bin/spawn is present to drain"
  fi
  if role_has_worker "$role" && unit_list_has "spawn-integrate.service" ${STATE_UNITS[@]+"${STATE_UNITS[@]}"}; then
    if ! stop_unit_tracked "$role" "spawn-integrate.service" "spawn-integrate.service"; then
      case "$LAST_PROBE_REASON" in
        "systemctl stop "*) die_refuse "systemctl stop spawn-integrate.service failed after drain" ;;
        *) die_refuse "$LAST_PROBE_REASON" ;;
      esac
    fi
  fi
}

run_init_db() {
  role_has_control_plane "$role" && [ "$skip_init_db" != "1" ] || return 0
  say "running schema migration check (spawn init-db)"
  if [ -n "${SPAWN_UPGRADE_INIT_DB_CMD:-}" ]; then
    run_without_lock_fd_redacted all bash -c "$SPAWN_UPGRADE_INIT_DB_CMD" || {
      LAST_PROBE_REASON="SPAWN_UPGRADE_INIT_DB_CMD failed"; return 1
    }
  else
    run_without_lock_fd_redacted stderr-only "$rsi_dir/bin/spawn" init-db || {
      LAST_PROBE_REASON="spawn init-db failed"; return 1
    }
  fi
}

record_control_plane_deploy_finished() {
  role_has_control_plane "$role" || return 0
  local target_tag=${1:-$version} reason=${2:-"self-upgrade $target_tag"}
  validate_release_tag "$target_tag" || { warn "deploy record: invalid target tag '$target_tag'; not recording deploy.finished"; return 0; }
  local release_dir="$rsi_dir/releases/$target_tag" landings_file head_sha spawn_bin rec_out="" rec_rc=0
  landings_file="$release_dir/feature-landings.json"
  is_real_dir "$release_dir" || { warn "deploy record: release directory missing or symlink: $release_dir; not recording deploy.finished"; return 0; }
  is_reg_file "$landings_file" && [ -s "$landings_file" ] || {
    warn "deploy record: $landings_file is missing, empty or a symlink; not recording deploy.finished for $target_tag (file-landed capabilities stay implemented until a deploy is recorded)"
    return 0
  }
  head_sha=$(jq -r '.head // empty' "$landings_file" 2>/dev/null) || head_sha=""
  [[ "$head_sha" =~ ^[0-9a-f]{40}$ ]] || {
    warn "deploy record: feature-landings.json .head is not a 40-character lowercase hex commit (got '${head_sha:0:12}'); not recording deploy.finished for $target_tag"
    return 0
  }
  [ -n "${SPAWN_DATABASE_URL:-}" ] || {
    warn "deploy record: SPAWN_DATABASE_URL is unset in the upgrade environment; \
not recording deploy.finished for $target_tag at ${head_sha:0:12}… \
(the feature map keeps file-landed capabilities at implemented with an unverified gap until a deploy is recorded)"
    return 0
  }
  spawn_bin="$release_dir/spawn"
  [ -x "$spawn_bin" ] && [ ! -L "$spawn_bin" ] || {
    warn "deploy record: release spawn binary is missing, not executable or a symlink: $spawn_bin; not recording deploy.finished"
    return 0
  }
  rec_out=$("$spawn_bin" mission deployed --head "$head_sha" --ok true --by owner --reason "$reason" 2>&1) || rec_rc=$?
  if [ "$rec_rc" -ne 0 ]; then
    warn "deploy record: 'spawn mission deployed' failed (rc=$rec_rc) for $target_tag; deploy.finished was NOT recorded: $(sanitize_text "$rec_out")"
    return 0
  fi
  say "recorded deploy.finished ok=true by=owner head=${head_sha:0:12}… reason=\"$reason\""
}

sync_controller_checkout() {
  local controller="$rsi_dir/controllers/spawn" missions="$rsi_dir/missions/spawn.git" current="" main script modules gate arch path
  [ -d "$controller" ] && [ -f "$controller/.controller" ] && [ -d "$missions" ] || return 0
  current=$(cat "$controller/.controller" 2>/dev/null) || current=""
  [[ $current =~ ^[0-9a-f]{40}$ ]] || return 0
  main=$(git --git-dir="$missions" rev-parse --verify --quiet main) || return 0
  [ "$current" != "$main" ] || return 0
  if ! git --git-dir="$missions" cat-file -e "$current^{commit}" 2>/dev/null; then
    warn "controller sync: $controller is on $current, which $missions does not hold; left alone"
    return 0
  fi
  script="$controller/deploy/controller.sh"
  [ -f "$script" ] || return 0
  modules="$controller/web/node_modules" gate="$controller/bin/spawn-gate"
  [ -d "$modules" ] || modules=""
  { [ -x "$gate" ] && [ ! -L "$gate" ]; } || gate=""
  local -a slots=()
  for arch in x86_64 aarch64; do
    path="$controller/bin/spawn-gate-linux-$arch"
    if [ -x "$path" ] && [ ! -L "$path" ]; then slots+=("--gate-linux-$arch" "$path"); fi
  done
  if SPAWN_BIN="$rsi_dir/bin/spawn" bash "$script" update spawn "$missions" "$main" "$modules" "$gate" ${slots[@]+"${slots[@]}"} >/dev/null 2>&1; then
    say "controller sync: controllers/spawn ${current:0:12} -> ${main:0:12}"
  else
    warn "controller sync: controller.sh update spawn failed; controllers/spawn stays on ${current:0:12} (update it by hand)"
  fi
}

parse_self_upgrade_args() {
  local -A val_flags=(
    [--rsi-dir]=rsi_dir [--unit-dir]=unit_dir [--role]=role [--version]=version
    [--update-id]=update_id [--systemd-run]=systemd_run_cmd [--serve-url]=serve_url
    [--serve-expect-codes]=serve_expect_codes [--gateway-url]=gateway_url
    [--gateway-expect-codes]=gateway_expect_codes [--serve-token-file]=serve_token_file
    [--pre-backup-cmd]=pre_backup_cmd [--backup-unit]=backup_unit
    [--drain-timeout]=drain_timeout [--probe-retries]=probe_retries
    [--probe-interval]=probe_interval [--probe-timeout]=probe_timeout
    [--worker-settle-secs]=worker_settle_secs [--watch-window-secs]=watch_window_secs
    [--systemctl]=systemctl_cmd [--curl]=curl_cmd
  )
  local -A bool_flags=(
    [--rollback]=rollback [--dry-run]=dry_run [--db-blind]=db_blind
    [--allow-no-active-units]=allow_no_active_units
    [--verify-feature-contract]=verify_feature_contract
    [--skip-backup]=skip_backup [--skip-init-db]=skip_init_db [--skip-drain]=skip_drain
  )
  while [ "$#" -gt 0 ]; do
    if [ -n "${val_flags[$1]+x}" ]; then
      [ "$#" -ge 2 ] && [ -n "$2" ] || die_usage "$1 requires a non-empty value"
      printf -v "${val_flags[$1]}" '%s' "$2"
      shift
    elif [ -n "${bool_flags[$1]+x}" ]; then
      printf -v "${bool_flags[$1]}" '%s' 1
    else
      case "$1" in
        --units) [ "$#" -ge 2 ] && [ -n "$2" ] || die_usage "$1 requires a non-empty value"; units_csv=$2; units_set=1; shift ;;
        --reason) [ "$#" -ge 2 ] || die_usage "--reason requires a value"; reason=$2; shift ;;
        -h | --help) usage ;;
        *) die_usage "unknown argument: $1" ;;
      esac
    fi
    shift
  done
  case "$role" in
    control-plane | worker-node | unified) ;;
    *) die_usage "--role must be 'control-plane', 'worker-node', or 'unified'" ;;
  esac
  [ "$rollback" -eq 0 ] || [ -z "$version" ] || die_usage "cannot combine --rollback with --version"
  [ "$rollback" -eq 1 ] || [ -n "$version" ] || die_usage "give either --version <tag> or --rollback"
  [ -z "$update_id" ] || [[ "$update_id" =~ ^[A-Za-z0-9._-]{1,64}$ ]] ||
    die_usage "--update-id must be 1-64 characters of [A-Za-z0-9._-]"
  require_nonneg_int "--drain-timeout" "$drain_timeout" 1
  require_nonneg_int "--probe-retries" "$probe_retries" 1
  require_nonneg_int "--probe-interval" "$probe_interval" 0
  require_nonneg_int "--probe-timeout" "$probe_timeout" 1
  require_nonneg_int "--worker-settle-secs" "$worker_settle_secs" 0
  require_nonneg_int "--watch-window-secs" "$watch_window_secs" 0
}

read_state_units_if_available() {
  local -n _su_state_ref=$1
  local state_file="$rsi_dir/upgrade-state.json" u
  local -a loaded=()
  [ -f "$state_file" ] || return 1
  while IFS= read -r u; do
    [ -n "$u" ] || continue
    u=$(canonical_unit_name "$u")
    unit_list_has "$u" ${loaded[@]+"${loaded[@]}"} || loaded+=("$u")
  done < <(jq -r '(.units // [])[]' "$state_file" 2>/dev/null || true)
  [ "${#loaded[@]}" -gt 0 ] || return 1
  _su_state_ref=("${loaded[@]}")
}

main() {
  init_upgrade_defaults
  trap cleanup_self_upgrade_tmp EXIT
  local -a orig_args=("$@") units=()
  parse_self_upgrade_args "$@"

  local tool
  for tool in jq sha256sum; do
    command -v "$tool" >/dev/null 2>&1 || die_refuse "required tool not found in PATH: $tool"
  done
  [ -d "$rsi_dir" ] || die_refuse "rsi directory not found: $rsi_dir"
  if [ "$dry_run" -eq 0 ]; then
    [ -n "$update_id" ] || update_id=$(new_update_id)
    local -a hosts=()
    resolve_units_for_role "$role" hosts installed
    handoff_if_self_hosted ${hosts[@]+"${hosts[@]}"} -- "${orig_args[@]}"
  fi
  acquire_upgrade_lock || die_refuse "another upgrade or watchdog holds $rsi_dir/self-upgrade.lock"

  [ "$dry_run" -eq 1 ] || settle_rollback_stopped_units "$role" || warn "could not update $(rollback_stopped_file)"
  if [ "$rollback" -eq 1 ]; then
    if [ "$units_set" -eq 1 ] || ! read_state_units_if_available units; then
      resolve_units_for_role "$role" units installed
    fi
    [ "$units_set" -eq 1 ] || add_rollback_stopped_units "$role" units
    filter_out_cleanly_stopped_units "$role" units
  else
    resolve_units_for_role "$role" units active
    [ "$units_set" -eq 1 ] || add_rollback_stopped_units "$role" units
  fi

  if [ "$rollback" -eq 0 ] && [ "${#units[@]}" -eq 0 ] && [ "$allow_no_active_units" -eq 0 ]; then
    die_refuse "no active units found for role $role; pass --allow-no-active-units to override"
  fi
  STATE_UNITS=(${units[@]+"${units[@]}"})
  assert_units_db_blind ${units[@]+"${units[@]}"}

  local cur_tag prev_tag
  cur_tag=$(link_release_tag "$rsi_dir/current")
  prev_tag=$(link_release_tag "$rsi_dir/previous")

  if [ "$rollback" -eq 1 ]; then
    [ -n "$prev_tag" ] || die_refuse "no previous symlink under $rsi_dir"
    validate_release_tag "$prev_tag" || die_refuse "invalid previous release tag '$prev_tag'"
    [ -d "$rsi_dir/releases/$prev_tag" ] || die_refuse "previous release directory missing: $rsi_dir/releases/$prev_tag"
    verify_release "$prev_tag" "$role"
    if [ "$dry_run" -eq 1 ]; then
      say "dry-run ok: would roll back ${cur_tag:-none} -> $prev_tag (role=$role units=${units[*]:-none})"
      exit 0
    fi
    perform_rollback "self-upgrade" "${cur_tag:-none}" "$prev_tag" "$role" \
      "${reason:-manual --rollback}" ${units[@]+"${units[@]}"} && exit 0 || exit 4
  fi

  verify_release "$version" "$role"
  if [ "$dry_run" -eq 1 ]; then
    say "dry-run ok: verified release $version for role $role (units: ${units[*]:-none})"
    exit 0
  fi

  prepare_web_assets "$version"
  run_pre_backup
  if role_has_worker "$role"; then drain_worker_before_switch; fi
  bootstrap_legacy_live_release cur_tag

  local started_ep started_iso prev_for_state watch_until fail_reason=""
  started_ep=$(now_epoch)
  started_iso=$(iso_from_epoch "$started_ep")
  if [ -n "$cur_tag" ] && [ "$cur_tag" != "$version" ] && [ -d "$rsi_dir/releases/$cur_tag" ]; then
    prev_for_state=$cur_tag
  else
    prev_for_state=$prev_tag
  fi

  say "impact: update_id=$update_id role=$role ${cur_tag:-none} -> $version restarts ${#units[@]} unit(s): \
${units[*]:-none}; HTTP/UI pause briefly while they restart, spawn-hc sessions survive and drained work resumes \
after the restart; a failed probe rolls back to ${prev_for_state:-none}"
  write_upgrade_state "upgrading" "$role" "$version" "$prev_for_state" "$started_iso" "$started_ep" 0 0 "" "activating $version"
  append_upgrade_audit "self-upgrade" "upgrading" "$role" "${cur_tag:-none}" "$version" "activating $version"

  activate_release_links "$version" 1
  write_upgrade_state "trial_prepared" "$role" "$version" "$prev_for_state" "$started_iso" "$started_ep" 0 0 "" "trial of $version prepared"
  append_upgrade_audit "self-upgrade" "trial_prepared" "$role" "${cur_tag:-none}" "$version" "trial of $version prepared"

  if ! sync_control_plane_feature_snapshot_dropins "$version" "$role" "${#units[@]}"; then
    fail_reason=${LAST_PROBE_REASON:-"control-plane feature snapshot drop-in sync failed"}
  elif ! run_init_db; then
    fail_reason=${LAST_PROBE_REASON:-"init-db failed"}
  elif ! restart_units "$role" ${units[@]+"${units[@]}"}; then
    fail_reason=${LAST_PROBE_REASON:-"unit restart failed"}
  elif ! probe_role_health "$role" "$probe_retries" "$probe_interval" ${units[@]+"${units[@]}"}; then
    fail_reason=${LAST_PROBE_REASON:-"health probe failed"}
  elif role_has_worker "$role" && ! verify_worker_settle "$worker_settle_secs" ${units[@]+"${units[@]}"}; then
    fail_reason=${LAST_PROBE_REASON:-"worker stability window failed"}
  fi

  if [ -n "$fail_reason" ]; then
    perform_rollback "self-upgrade" "$version" "$prev_for_state" "$role" "$fail_reason" \
      ${units[@]+"${units[@]}"} && exit 3 || exit 4
  fi

  local finish_ep active_reason="verified healthy" state_reason=""
  finish_ep=$(now_epoch)
  watch_until=$((finish_ep + watch_window_secs))
  if [ "${#units[@]}" -eq 0 ]; then
    active_reason="staged (0 active units; no units restarted or verified)"
    state_reason=$active_reason
  fi
  unmark_rollback_stopped_units "$role" ${units[@]+"${units[@]}"} || warn "could not update $(rollback_stopped_file)"
  write_upgrade_state "active" "$role" "$version" "$prev_for_state" "$started_iso" "$started_ep" "$watch_until" 0 "" "$state_reason"
  append_upgrade_audit "self-upgrade" "active" "$role" "${cur_tag:-none}" "$version" "$active_reason"
  if [ "${#units[@]}" -eq 0 ]; then
    say "upgrade staged (0 active units; no units verified): role=$role current=$version previous=${prev_for_state:-none} watch_until=$watch_until"
  else
    say "upgrade active: role=$role current=$version previous=${prev_for_state:-none} watch_until=$watch_until"
  fi
  record_control_plane_deploy_finished "$version" "self-upgrade $version"
  prune_old_releases "$version" "$prev_for_state" || warn "post-upgrade release prune failed"
  if [ "$role" = "worker-node" ] || [ "$role" = "unified" ]; then sync_controller_checkout; fi
  exit 0
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then main "$@"; fi
