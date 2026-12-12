#!/usr/bin/env bash
# Zero-downtime smooth self-upgrade for immutable Spawn releases (T0.3a).
#
#   deploy/self-upgrade.sh --role <control-plane|worker-node|unified> --version <tag> [options]
#   deploy/self-upgrade.sh --role <control-plane|worker-node|unified> --rollback [--reason <text>] [options]
#
# Immutable release layout under --rsi-dir (default ~/.local/share/spawn-rsi):
#   releases/<tag>/          spawn, [spawn-node-gateway], [spawn-hc], [spawn-node],
#                            [web/dist/... | web.tar.gz], SHA256SUMS
#   web-extracted/<tag>/     verified web payload extracted from web.tar.gz (outside releases/)
#   current -> releases/<tag>
#   previous -> releases/<prev-tag>
#   bin/<binary> -> ../current/<binary>
#   web -> web-extracted/<tag> | current/web/dist | current/web
#   upgrade-state.json       sanitized closed-state record
#                            (status: upgrading|trial_prepared|active|rolled_back|
#                            rollback_failed|superseded), keyed by its `update_id`
#   upgrade-audit.jsonl      sanitized append-only transition log (secrets redacted)
#   upgrade-logs/<update_id>.log  output of a run handed off to a transient unit
#
# Activation gate and update_id (#623): every non-dry-run run gets one
# `update_id` (`--update-id <id>`, else `upd-<utc>-<random>`), written into
# upgrade-state.json and every audit line of its transitions: `upgrading`
# (Pending) before the switch, `trial_prepared` once the new release is
# linked and before its units restart, then `active` (Committed) only after
# every probe passed, or `rolled_back` / `rollback_failed` with the reason.
# A watchdog rollback keeps the update_id of the upgrade it undoes, so
# `/api/home` (`upgrade.last`) tells the operator which update was rolled back.
# Before the switch the run prints one `impact:` line (the units it restarts,
# the brief HTTP/UI interruption, spawn-hc sessions surviving).
#
# Self-hosted runs (#623): a non-dry-run started from inside the cgroup of a
# unit it would restart (a terminal or agent under spawn-serve.service, say)
# would be killed by its own restart. It detects that (its /proc/self/cgroup
# path at or under the unit's `ControlGroup`), and re-runs itself detached in
# a transient unit (`--systemd-run`, default `systemd-run --user`, with
# `--collect --wait`), passing its SPAWN_* environment by name and its
# update_id, writing to upgrade-logs/<update_id>.log.
#
# Safety invariants:
#   - Verifies SHA256SUMS (strict multi-path mapping + symlink escape check),
#     refuses unlisted entries in the release root (and links only executables
#     verified in SHA256SUMS into bin/), checks tar member types/paths/modes
#     (only '-' files and 'd' dirs; zero symlinks, hardlinks, devices/FIFOs, or
#     setuid/setgid bits), and refuses unlisted web/ or web.tar.gz BEFORE touching
#     current, previous, bin/, or web symlinks.
#   - First upgrade from a non-symlink live layout (bin/* regular executables +
#     web/ directory, no current/previous) snapshots the live binaries and web/
#     into releases/pre-upgrade-<utc-ts>/ with generated SHA256SUMS before
#     switching symlinks so rollback preserves every legacy binary and UI asset.
#   - Never sources or prints spawn.env or credential files; URLs (`scheme://...`),
#     `Authorization:` / `Cookie:` / `Set-Cookie:` headers, `Bearer`/`Basic` tokens,
#     JSON/key-value/CLI-flag secrets (`password`, `passwd`, `passphrase`, `token`,
#     `secret`, `api[_-]?key`, `access[_-]?token`, `refresh[_-]?token`,
#     `private[_-]?key`, `client[_-]?secret`, `session`, `key`), and bare `sk-...`
#     tokens are redacted across script stdout/stderr, `upgrade-state.json`,
#     `upgrade-audit.jsonl`, and captured backup hook / drain / `init-db` output.
#     The ONE narrow exception is the optional Feature Map contract probe: when
#     `--serve-token-file <path>` (or `SPAWN_SERVE_TOKEN_FILE` / inline
#     `SPAWN_SERVE_TOKEN`) is configured, only the bearer token is read from the
#     named file in memory (grep/parse, never sourced, never echoed) and handed
#     to curl through a stdin config (`curl -K -`), so the token never appears in
#     argv where `ps` can see it. Lock FD is closed before invoking hooks or
#     restarted processes.
#   - Owner-stopped units (`ActiveState=inactive`, `SubState=dead`, `Result=success`)
#     are never started during upgrades or rollbacks and are excluded from watchdog
#     failure counts; restarts pass `--job-mode=ignore-requirements` so `Wants=`
#     dependencies (e.g. `spawn-integrate.service` -> `spawn-loop.service`) never
#     pull up an owner-stopped peer unit. Zero active units fail closed on
#     upgrade unless --allow-no-active-units is given (which records `staged (0
#     active units; no units restarted or verified)` instead of `verified healthy`).
#   - Role boundaries (honest systemd contract):
#     * --role control-plane: runs pre-backup hook when configured, flips
#       symlinks, runs `spawn init-db`, restarts spawn-node-gateway then
#       spawn-serve, probes health, and auto-rolls back on failure (exit 3).
#     * --role worker-node --db-blind: for stateless remote nodes (e.g.
#       spawn-node.service); hard-refuses BEFORE switching symlinks if any target
#       unit's ExecStartPre invokes `init-db`. Safe to roll out before control-plane.
#     * --role worker-node (fleet host with spawn-loop.service): spawn-loop's
#       systemd ExecStartPre runs `spawn init-db` with the new binary on restart,
#       so fleet workers upgrade AFTER control-plane R2 backup & migration (or
#       pass --pre-backup-cmd / --backup-unit). Drains spawn-integrate via Epoch
#       Drain, preserves independent spawn-hc process trees, and enforces a
#       worker settle window (--worker-settle-secs, default 5) against crash loops.
#     * --role unified: co-located control-plane + worker host (pre-backup ->
#       drain & clean stop spawn-integrate -> symlink switch -> drop-ins ->
#       `spawn init-db` -> ordered restart of spawn-node-gateway, spawn-serve,
#       spawn-loop, spawn-integrate, and active spawn-node -> HTTP/feature-
#       contract probes + worker settle window -> symmetric rollback).
#   - Feature Map contract gate (control-plane and unified, OPT-IN and therefore
#     100% compatible with every existing caller when unset): enabled by
#     `--verify-feature-contract` / `SPAWN_UPGRADE_VERIFY_FEATURE_CONTRACT=1`,
#     or whenever a serve token source is present (`--serve-token-file` /
#     `SPAWN_SERVE_TOKEN_FILE` / `SPAWN_SERVE_TOKEN`). After the units and the
#     plain HTTP probes pass, `probe_role_health` additionally verifies against
#     the head shipped by the release currently linked at `$rsi_dir/current`
#     (read from `releases/<tag>/feature-landings.json` `.head`, 40 lowercase
#     hex): `GET <serve-url>api/features` is HTTP 200 with
#     `(.server_build_head // .main_landings.head) == <head>`, a valid
#     `live_anchor` object, and valid `missions[*].graph.single_truth_counts`
#     when missions are present, and
#     `GET <serve-url>api/features/truth` is HTTP 200 with
#     `snapshot_head == <head>` and `purity.clean == true`. Any mismatch,
#     non-200 or invalid JSON fails the probe and triggers the SAME automatic
#     rollback as any other health failure. Because `deploy.finished` for the
#     new tag is recorded only AFTER this whole probe chain succeeds, a failed
#     contract gate never leaves a forward deploy anchor; the rollback then
#     records `deploy.finished` for the restored `prev_tag` with a
#     `rollback <from> -> <prev>` reason, so the live anchor follows the
#     rollback symmetrically.
#
#   - Controller sync (worker-node and unified, after a successful upgrade):
#     when `$rsi_dir/controllers/spawn` and `$rsi_dir/missions/spawn.git`
#     exist and the controller tree's commit is not main, `controller.sh
#     update spawn` builds and activates main's generation, keeping the
#     live generation's `web/node_modules` and `bin/spawn-gate*` slots. It
#     is best-effort: a failure warns, and the upgrade stays successful.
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
LOCK_FD=9
_TMP_SUMS=""
_TMP_CMD_OUT=""
_TMP_CMD_ERR=""

cleanup_self_upgrade_tmp() {
  if [ -n "${_TMP_SUMS-}" ] && [ -e "$_TMP_SUMS" ]; then
    rm -f -- "$_TMP_SUMS"
  fi
  if [ -n "${_TMP_CMD_OUT-}" ] && [ -e "$_TMP_CMD_OUT" ]; then
    rm -f -- "$_TMP_CMD_OUT"
  fi
  if [ -n "${_TMP_CMD_ERR-}" ] && [ -e "$_TMP_CMD_ERR" ]; then
    rm -f -- "$_TMP_CMD_ERR"
  fi
}

redact_secrets_stream() {
  sed -E \
    -e 's#[A-Za-z][A-Za-z0-9+.-]*://[^[:space:]"'\''<>]+#<url>#g' \
    -e 's#([Aa][Uu][Tt][Hh][Oo][Rr][Ii][Zz][Aa][Tt][Ii][Oo][Nn][[:space:]]*:[[:space:]]*)(([Bb][Ee][Aa][Rr][Ee][Rr]|[Bb][Aa][Ss][Ii][Cc])[[:space:]]+)?[^[:space:]"'\'',;]+#\1<redacted>#g' \
    -e 's#(([Ss][Ee][Tt]-)?[Cc][Oo][Oo][Kk][Ii][Ee][[:space:]]*:[[:space:]]*)([A-Za-z0-9_.-]+=[^[:space:]"'\'',;]+([[:space:]]*;[[:space:]]*[A-Za-z0-9_.-]+=[^[:space:]"'\'',;]+)*|[^[:space:]"'\'',;]+)#\1<redacted>#g' \
    -e 's#([Bb][Ee][Aa][Rr][Ee][Rr]|[Bb][Aa][Ss][Ii][Cc])[[:space:]]+[^[:space:]"'\'',;]+#\1 <redacted>#g' \
    -e 's#("(([Kk][Ee][Yy])|([A-Za-z0-9_.-]*[_-][Kk][Ee][Yy])|([A-Za-z0-9_.-]*([Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Pp][Aa][Ss][Ss][Ww][Dd]|[Pp][Aa][Ss][Ss][Pp][Hh][Rr][Aa][Ss][Ee]|[Tt][Oo][Kk][Ee][Nn]|[Ss][Ee][Cc][Rr][Ee][Tt]|[Ss][Ee][Ss][Ss][Ii][Oo][Nn])))"[[:space:]]*:[[:space:]]*)"([^"\\]|\\.)*"#\1"<redacted>"#g' \
    -e 's#('\''(([Kk][Ee][Yy])|([A-Za-z0-9_.-]*[_-][Kk][Ee][Yy])|([A-Za-z0-9_.-]*([Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Pp][Aa][Ss][Ss][Ww][Dd]|[Pp][Aa][Ss][Ss][Pp][Hh][Rr][Aa][Ss][Ee]|[Tt][Oo][Kk][Ee][Nn]|[Ss][Ee][Cc][Rr][Ee][Tt]|[Ss][Ee][Ss][Ss][Ii][Oo][Nn])))'\''[[:space:]]*:[[:space:]]*)'\''[^'\'']*'\''#\1'\''<redacted>'\''#g' \
    -e 's#(--([Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Pp][Aa][Ss][Ss][Ww][Dd]|[Pp][Aa][Ss][Ss][Pp][Hh][Rr][Aa][Ss][Ee]|[Tt][Oo][Kk][Ee][Nn]|[Ss][Ee][Cc][Rr][Ee][Tt]|[Aa][Pp][Ii][_-]?[Kk][Ee][Yy]|[Aa][Cc][Cc][Ee][Ss][Ss][_-]?[Tt][Oo][Kk][Ee][Nn]|[Rr][Ee][Ff][Rr][Ee][Ss][Hh][_-]?[Tt][Oo][Kk][Ee][Nn]|[Pp][Rr][Ii][Vv][Aa][Tt][Ee][_-]?[Kk][Ee][Yy]|[Cc][Ll][Ii][Ee][Nn][Tt][_-]?[Ss][Ee][Cc][Rr][Ee][Tt]|[Ss][Ee][Ss][Ss][Ii][Oo][Nn]|[Kk][Ee][Yy])[[:space:]]+)("([^"\\]|\\.)*"|'\''[^'\'']*'\''|[^[:space:]"'\'',;]+)#\1<redacted>#g' \
    -e 's#(([Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Pp][Aa][Ss][Ss][Ww][Dd]|[Pp][Aa][Ss][Ss][Pp][Hh][Rr][Aa][Ss][Ee]|[Tt][Oo][Kk][Ee][Nn]|[Ss][Ee][Cc][Rr][Ee][Tt]|[Aa][Pp][Ii][_-]?[Kk][Ee][Yy]|[Aa][Cc][Cc][Ee][Ss][Ss][_-]?[Tt][Oo][Kk][Ee][Nn]|[Rr][Ee][Ff][Rr][Ee][Ss][Hh][_-]?[Tt][Oo][Kk][Ee][Nn]|[Pp][Rr][Ii][Vv][Aa][Tt][Ee][_-]?[Kk][Ee][Yy]|[Cc][Ll][Ii][Ee][Nn][Tt][_-]?[Ss][Ee][Cc][Rr][Ee][Tt]|[Ss][Ee][Ss][Ss][Ii][Oo][Nn])[[:space:]]*[:=][[:space:]]*)"([^"\\]|\\.)*"#\1"<redacted>"#g' \
    -e 's#(([Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Pp][Aa][Ss][Ss][Ww][Dd]|[Pp][Aa][Ss][Ss][Pp][Hh][Rr][Aa][Ss][Ee]|[Tt][Oo][Kk][Ee][Nn]|[Ss][Ee][Cc][Rr][Ee][Tt]|[Aa][Pp][Ii][_-]?[Kk][Ee][Yy]|[Aa][Cc][Cc][Ee][Ss][Ss][_-]?[Tt][Oo][Kk][Ee][Nn]|[Rr][Ee][Ff][Rr][Ee][Ss][Hh][_-]?[Tt][Oo][Kk][Ee][Nn]|[Pp][Rr][Ii][Vv][Aa][Tt][Ee][_-]?[Kk][Ee][Yy]|[Cc][Ll][Ii][Ee][Nn][Tt][_-]?[Ss][Ee][Cc][Rr][Ee][Tt]|[Ss][Ee][Ss][Ss][Ii][Oo][Nn])[[:space:]]*[:=][[:space:]]*)'\''[^'\'']*'\''#\1'\''<redacted>'\''#g' \
    -e 's#(([Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Pp][Aa][Ss][Ss][Ww][Dd]|[Pp][Aa][Ss][Ss][Pp][Hh][Rr][Aa][Ss][Ee]|[Tt][Oo][Kk][Ee][Nn]|[Ss][Ee][Cc][Rr][Ee][Tt]|[Aa][Pp][Ii][_-]?[Kk][Ee][Yy]|[Aa][Cc][Cc][Ee][Ss][Ss][_-]?[Tt][Oo][Kk][Ee][Nn]|[Rr][Ee][Ff][Rr][Ee][Ss][Hh][_-]?[Tt][Oo][Kk][Ee][Nn]|[Pp][Rr][Ii][Vv][Aa][Tt][Ee][_-]?[Kk][Ee][Yy]|[Cc][Ll][Ii][Ee][Nn][Tt][_-]?[Ss][Ee][Cc][Rr][Ee][Tt]|[Ss][Ee][Ss][Ss][Ii][Oo][Nn])[[:space:]]*[:=][[:space:]]*)[^][:space:]"'\'',;}]+#\1<redacted>#g' \
    -e 's#(^|[^A-Za-z0-9])([Kk][Ee][Yy][[:space:]]*[:=][[:space:]]*)"([^"\\]|\\.)*"#\1\2"<redacted>"#g' \
    -e 's#(^|[^A-Za-z0-9])([Kk][Ee][Yy][[:space:]]*[:=][[:space:]]*)'\''[^'\'']*'\''#\1\2'\''<redacted>'\''#g' \
    -e 's#(^|[^A-Za-z0-9])([Kk][Ee][Yy][[:space:]]*[:=][[:space:]]*)[^][:space:]"'\'',;}]+#\1\2<redacted>#g' \
    -e 's#(^|[^A-Za-z0-9_-])sk-[A-Za-z0-9._-]{4,}#\1<redacted>#g'
}

redact_secrets() {
  local raw=${1-}
  printf '%s' "$raw" | tr '\n\r\t' '   ' | redact_secrets_stream
}

sanitize_text() {
  redact_secrets "${1-}" | head -c 300
}

say() { printf '%s: %s\n' "$UPGRADE_PROG" "$(redact_secrets "$*")"; }
warn() { printf '%s: %s\n' "$UPGRADE_PROG" "$(redact_secrets "$*")" >&2; }
die_usage() { warn "$*"; exit 2; }
die_refuse() { warn "refused: $*"; exit 1; }

usage() {
  sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//' >&2
  exit 2
}

init_upgrade_defaults() {
  rsi_dir=${SPAWN_RSI_DIR:-${SPAWN_LIVE:-$HOME/.local/share/spawn-rsi}}
  unit_dir=${SPAWN_UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}
  role=""
  version=""
  rollback=0
  reason=""
  dry_run=0
  update_id=""
  systemd_run_cmd="systemd-run --user"
  units_csv=""
  units_set=0
  db_blind=${SPAWN_UPGRADE_DB_BLIND:-0}
  allow_no_active_units=${SPAWN_UPGRADE_ALLOW_NO_ACTIVE_UNITS:-0}
  serve_url=${SPAWN_UPGRADE_SERVE_URL:-http://127.0.0.1:8787/}
  serve_expect_codes=${SPAWN_UPGRADE_SERVE_EXPECT_CODES:-200}
  gateway_url=${SPAWN_UPGRADE_GATEWAY_URL:-http://127.0.0.1:18096/}
  gateway_expect_codes=${SPAWN_UPGRADE_GATEWAY_EXPECT_CODES:-200,400,401,403,404,405}
  # Optional fail-closed Feature Map contract gate (all off/empty by default,
  # so existing callers and tests are unchanged). A token source alone also
  # turns the gate on: an authenticated contract verification is expected.
  verify_feature_contract=${SPAWN_UPGRADE_VERIFY_FEATURE_CONTRACT:-0}
  serve_token_file=${SPAWN_SERVE_TOKEN_FILE:-}
  serve_token=${SPAWN_SERVE_TOKEN:-}
  # Watchdog-only lightweight truth endpoint hook; a plain self-upgrade run
  # leaves this empty. upgrade-watchdog.sh publishes its --truth-url /
  # SPAWN_WATCHDOG_TRUTH_URL here after its own argument resolution.
  watchdog_truth_url=""
  pre_backup_cmd=${SPAWN_UPGRADE_PRE_BACKUP_CMD:-}
  backup_unit=${SPAWN_UPGRADE_BACKUP_UNIT:-}
  skip_backup=0
  skip_init_db=${SPAWN_UPGRADE_SKIP_INIT_DB:-0}
  skip_drain=0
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

role_has_control_plane() {
  [ "$1" = "control-plane" ] || [ "$1" = "unified" ]
}

role_has_worker() {
  [ "$1" = "worker-node" ] || [ "$1" = "unified" ]
}

run_without_lock_fd() {
  (
    eval "exec ${LOCK_FD}>&-"
    "$@"
  )
}

run_without_lock_fd_redacted() {
  local mode=$1
  shift
  local out_tmp err_tmp rc=0
  out_tmp=$(mktemp "${TMPDIR:-/tmp}/spawn-self-upgrade-out.XXXXXX")
  chmod 0600 "$out_tmp"
  _TMP_CMD_OUT=$out_tmp
  if [ "$mode" = "stderr-only" ]; then
    run_without_lock_fd "$@" >/dev/null 2>"$out_tmp" || rc=$?
    if [ -s "$out_tmp" ]; then
      redact_secrets_stream <"$out_tmp" >&2
    fi
    rm -f -- "$out_tmp"
    _TMP_CMD_OUT=""
    return "$rc"
  fi
  err_tmp=$(mktemp "${TMPDIR:-/tmp}/spawn-self-upgrade-err.XXXXXX")
  chmod 0600 "$err_tmp"
  _TMP_CMD_ERR=$err_tmp
  run_without_lock_fd "$@" >"$out_tmp" 2>"$err_tmp" || rc=$?
  if [ -s "$out_tmp" ]; then
    redact_secrets_stream <"$out_tmp"
  fi
  if [ -s "$err_tmp" ]; then
    redact_secrets_stream <"$err_tmp" >&2
  fi
  rm -f -- "$out_tmp" "$err_tmp"
  _TMP_CMD_OUT=""
  _TMP_CMD_ERR=""
  return "$rc"
}

now_epoch() {
  if [ -n "${SPAWN_UPGRADE_NOW_EPOCH:-}" ]; then
    printf '%s' "$SPAWN_UPGRADE_NOW_EPOCH"
  else
    date -u +%s
  fi
}

iso_from_epoch() {
  local ts=$1
  date -u -d "@$ts" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null ||
    date -u -r "$ts" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null ||
    date -u +%Y-%m-%dT%H:%M:%SZ
}

compact_utc_from_epoch() {
  local ts=$1
  date -u -d "@$ts" +%Y%m%dT%H%M%SZ 2>/dev/null ||
    date -u -r "$ts" +%Y%m%dT%H%M%SZ 2>/dev/null ||
    date -u +%Y%m%dT%H%M%SZ
}

require_nonneg_int() {
  local name=$1 val=$2 min=${3:-0}
  [[ "$val" =~ ^[0-9]+$ ]] || die_usage "$name must be a non-negative integer, not '$val'"
  [ "$val" -ge "$min" ] || die_usage "$name must be >= $min, not '$val'"
}

split_cmd_array() {
  local cmd_str=$1 out_name=$2
  # Intentionally splits on whitespace into command + args without eval.
  local -a parts=()
  IFS=' ' read -r -a parts <<<"$cmd_str"
  [ "${#parts[@]}" -gt 0 ] || die_usage "empty command override"
  eval "$out_name=(\"\${parts[@]}\")"
}

validate_release_tag() {
  local tag=$1
  [[ "$tag" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || return 1
  [[ "$tag" != */* ]] || return 1
  return 0
}

link_release_tag() {
  local link_path=$1 raw base dir_name parent_name
  [ -L "$link_path" ] || return 0
  raw=$(readlink -- "$link_path") || return 0
  raw=${raw%/}
  base=${raw##*/}
  parent_name=$(dirname -- "$raw")
  dir_name=${parent_name##*/}
  if [ "$dir_name" = "releases" ] && validate_release_tag "$base"; then
    printf '%s' "$base"
    return 0
  fi
  return 0
}

atomic_symlink() {
  local target=$1 link=$2 parent base tmp
  parent=$(dirname -- "$link")
  base=$(basename -- "$link")
  mkdir -p "$parent"
  tmp="$parent/.${base}.tmp.$$"
  rm -f -- "$tmp"
  ln -s -- "$target" "$tmp"
  mv -Tf -- "$tmp" "$link"
}

validate_archive_member_path() {
  local rel=$1
  [ -n "$rel" ] || return 0
  [[ "$rel" != /* ]] || die_refuse "web.tar.gz contains absolute path: $rel"
  [[ "$rel" != *\\* ]] || die_refuse "web.tar.gz contains backslash: $rel"
  if [[ "$rel" == ".." || "$rel" == ../* || "$rel" == */../* || "$rel" == */.. ]]; then
    die_refuse "web.tar.gz contains path traversal: $rel"
  fi
}

validate_web_tarball() {
  local tarball=$1
  command -v tar >/dev/null 2>&1 || die_refuse "required tool not found in PATH: tar"

  local tz_out tv_out
  tz_out=$(LC_ALL=C tar -tzf "$tarball" 2>/dev/null) ||
    die_refuse "cannot list web.tar.gz: $tarball"
  tv_out=$(LC_ALL=C tar -tvzf "$tarball" 2>/dev/null) ||
    die_refuse "cannot inspect web.tar.gz members: $tarball"

  [ -n "$tz_out" ] && [ -n "$tv_out" ] || die_refuse "web.tar.gz is empty: $tarball"

  local entry tz_count=0 tv_count=0 has_reg_file=0
  while IFS= read -r entry; do
    [ -n "$entry" ] || continue
    tz_count=$((tz_count + 1))
    validate_archive_member_path "$entry"
  done <<<"$tz_out"

  local line ftype perms mpath
  local tv_re='^([a-zA-Z-])([rwxstST-]{9})[+.]?[[:space:]]+[^[:space:]]+[[:space:]]+[0-9,]+[[:space:]]+[0-9]{4}-[0-9]{2}-[0-9]{2}[[:space:]]+[0-9]{2}:[0-9]{2}(:[0-9]{2})?[[:space:]]+(.+)$'
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    tv_count=$((tv_count + 1))
    if [[ ! "$line" =~ $tv_re ]]; then
      die_refuse "web.tar.gz contains unparseable tar member listing"
    fi
    ftype=${BASH_REMATCH[1]}
    perms=${BASH_REMATCH[2]}
    mpath=${BASH_REMATCH[4]}
    case "$ftype" in
      -)
        has_reg_file=1
        ;;
      d) ;;
      l | h)
        die_refuse "web.tar.gz rejects link member (type=$ftype): $mpath"
        ;;
      *)
        die_refuse "web.tar.gz rejects non-regular member (type=$ftype): $mpath"
        ;;
    esac
    if [[ "$perms" == *[sS]* ]]; then
      die_refuse "web.tar.gz rejects setuid/setgid permissions ($perms): $mpath"
    fi
    validate_archive_member_path "$mpath"
  done <<<"$tv_out"

  [ "$tz_count" -eq "$tv_count" ] && [ "$has_reg_file" -eq 1 ] ||
    die_refuse "web.tar.gz contains no regular web assets"
}

verify_release() {
  local tag=$1 check_role=$2
  validate_release_tag "$tag" || die_refuse "invalid release version tag '$tag'"
  local release_dir="$rsi_dir/releases/$tag"
  [ -d "$release_dir" ] && [ ! -L "$release_dir" ] ||
    die_refuse "release directory missing or symlink: $release_dir"
  local release_real
  release_real=$(readlink -f -- "$release_dir") || die_refuse "cannot resolve $release_dir"

  local sums_file="$release_dir/SHA256SUMS"
  [ -f "$sums_file" ] && [ ! -L "$sums_file" ] && [ -s "$sums_file" ] ||
    die_refuse "missing or empty SHA256SUMS in $release_dir"

  _TMP_SUMS=$(mktemp "${TMPDIR:-/tmp}/spawn-self-upgrade-sums.XXXXXX")
  : >"$_TMP_SUMS"

  local -A seen_paths=()
  local line lineno=0 hex rel target_real
  while IFS= read -r line || [ -n "$line" ]; do
    lineno=$((lineno + 1))
    [[ "$line" != *$'\r' ]] || die_refuse "SHA256SUMS:$lineno contains CR"
    [[ "$line" =~ ^[[:space:]]*$ ]] && continue
    [[ "$line" =~ ^[[:space:]]*# ]] && continue
    if [[ ! "$line" =~ ^([0-9a-fA-F]{64})\ ([ \*])(.+)$ ]]; then
      die_refuse "SHA256SUMS:$lineno is malformed"
    fi
    hex=${BASH_REMATCH[1]}
    rel=${BASH_REMATCH[3]}
    while [[ "$rel" == ./* ]]; do
      rel=${rel#./}
    done
    [ -n "$rel" ] || die_refuse "SHA256SUMS:$lineno empty path"
    [[ "$rel" != /* ]] || die_refuse "SHA256SUMS:$lineno absolute path rejected: $rel"
    [[ "$rel" != *\\* ]] || die_refuse "SHA256SUMS:$lineno backslash rejected: $rel"
    [[ "$rel" != . ]] || die_refuse "SHA256SUMS:$lineno invalid '.' path"
    [[ "$rel" != */ ]] || die_refuse "SHA256SUMS:$lineno directory path rejected: $rel"
    if [[ "$rel" == ".." || "$rel" == ../* || "$rel" == */../* || "$rel" == */.. || "$rel" == */./* || "$rel" == */. ]]; then
      die_refuse "SHA256SUMS:$lineno path traversal rejected: $rel"
    fi
    [ -z "${seen_paths[$rel]+x}" ] || die_refuse "SHA256SUMS:$lineno duplicate entry: $rel"
    seen_paths["$rel"]=1

    [ -f "$release_dir/$rel" ] && [ ! -L "$release_dir/$rel" ] ||
      die_refuse "SHA256SUMS:$lineno missing or symlink file: $rel"
    target_real=$(readlink -f -- "$release_dir/$rel") ||
      die_refuse "SHA256SUMS:$lineno cannot resolve $rel"
    case "$target_real" in
      "$release_real"/*) ;;
      *) die_refuse "SHA256SUMS:$lineno resolves outside release dir: $rel" ;;
    esac

    printf '%s  %s\n' "${hex,,}" "$rel" >>"$_TMP_SUMS"
  done <"$sums_file"

  [ "${#seen_paths[@]}" -gt 0 ] || die_refuse "SHA256SUMS contains no entries"

  if ! (cd "$release_dir" && sha256sum -c --strict "$_TMP_SUMS" >/dev/null 2>&1); then
    die_refuse "SHA256SUMS checksum verification failed for release $tag"
  fi
  rm -f -- "$_TMP_SUMS"
  _TMP_SUMS=""

  # Verify required and optional binaries are checksummed regular executable files.
  local bin
  [ -n "${seen_paths[spawn]+x}" ] || die_refuse "SHA256SUMS missing required entry 'spawn'"
  [ -x "$release_dir/spawn" ] || die_refuse "release binary not executable: $release_dir/spawn"

  if role_has_control_plane "$check_role"; then
    [ -n "${seen_paths[spawn-node-gateway]+x}" ] ||
      die_refuse "SHA256SUMS missing required control-plane binary 'spawn-node-gateway'"
    [ -x "$release_dir/spawn-node-gateway" ] ||
      die_refuse "release binary not executable: $release_dir/spawn-node-gateway"
  fi

  for bin in spawn-node-gateway spawn-hc spawn-node; do
    if [ -e "$release_dir/$bin" ] || [ -L "$release_dir/$bin" ]; then
      [ -n "${seen_paths[$bin]+x}" ] ||
        die_refuse "present binary '$bin' is missing from SHA256SUMS"
      [ -f "$release_dir/$bin" ] && [ ! -L "$release_dir/$bin" ] && [ -s "$release_dir/$bin" ] && [ -x "$release_dir/$bin" ] ||
        die_refuse "release binary '$bin' must be a non-empty regular executable file"
    fi
  done

  # Refuse any unlisted or non-regular entry in the release root (web/ is verified below).
  local entry base
  shopt -s nullglob dotglob
  for entry in "$release_dir"/*; do
    base=$(basename -- "$entry")
    case "$base" in
      . | .. | SHA256SUMS | web) continue ;;
    esac
    if [ -L "$entry" ]; then
      shopt -u nullglob dotglob
      die_refuse "symlink entry rejected in release root: $base"
    fi
    if [ -d "$entry" ]; then
      shopt -u nullglob dotglob
      die_refuse "unlisted directory rejected in release root: $base"
    fi
    if [ ! -f "$entry" ]; then
      shopt -u nullglob dotglob
      die_refuse "non-regular entry rejected in release root: $base"
    fi
    if [ -z "${seen_paths[$base]+x}" ]; then
      shopt -u nullglob dotglob
      die_refuse "unverified entry in release root missing from SHA256SUMS: $base"
    fi
    if [ "$base" != "web.tar.gz" ] && [ -x "$entry" ] && [ ! -s "$entry" ]; then
      shopt -u nullglob dotglob
      die_refuse "release executable '$base' must be non-empty"
    fi
  done
  shopt -u nullglob dotglob

  local has_web_tar=0 has_web_dist_entry=0 has_any_web_entry=0 key
  [ -n "${seen_paths[web.tar.gz]+x}" ] && has_web_tar=1
  for key in "${!seen_paths[@]}"; do
    case "$key" in
      web/dist/*)
        has_web_dist_entry=1
        has_any_web_entry=1
        ;;
      web/*)
        has_any_web_entry=1
        ;;
    esac
  done

  if role_has_control_plane "$check_role" && [ "$has_web_tar" -eq 0 ] && [ "$has_web_dist_entry" -eq 0 ]; then
    die_refuse "control-plane release missing SHA256SUMS coverage for web/dist/* or web.tar.gz"
  fi

  if [ "$has_web_tar" -eq 1 ]; then
    # Refuse unlisted pre-existing web/ directories alongside web.tar.gz so unverified UI content cannot slip through.
    if [ -e "$release_dir/web" ] || [ -L "$release_dir/web" ]; then
      die_refuse "release with web.tar.gz cannot contain pre-existing web/ directory: $release_dir/web"
    fi
    if [ "$has_any_web_entry" -eq 1 ]; then
      die_refuse "SHA256SUMS cannot mix web.tar.gz with web/* file entries"
    fi
    validate_web_tarball "$release_dir/web.tar.gz"
  else
    if [ -e "$release_dir/web.tar.gz" ] || [ -L "$release_dir/web.tar.gz" ]; then
      die_refuse "unlisted web.tar.gz present without SHA256SUMS entry"
    fi
    if [ -e "$release_dir/web" ] || [ -L "$release_dir/web" ]; then
      [ -d "$release_dir/web" ] && [ ! -L "$release_dir/web" ] ||
        die_refuse "web must be a regular directory"
      if [ -e "$release_dir/web/dist" ] || [ -L "$release_dir/web/dist" ]; then
        [ -d "$release_dir/web/dist" ] && [ ! -L "$release_dir/web/dist" ] ||
          die_refuse "web/dist must be a regular directory"
      fi
      local wf wrel
      while IFS= read -r -d '' wf; do
        [ -f "$wf" ] && [ ! -L "$wf" ] || die_refuse "non-regular or symlink entry rejected inside web/: $wf"
        wrel=${wf#"$release_dir/"}
        [ -n "${seen_paths[$wrel]+x}" ] ||
          die_refuse "unverified file inside web/ missing from SHA256SUMS: $wrel"
      done < <(find "$release_dir/web" ! -type d -print0)
      if [ -n "$(find "$release_dir/web" -perm /6000 -print -quit 2>/dev/null)" ]; then
        die_refuse "setuid/setgid permissions rejected inside $release_dir/web"
      fi
    fi
  fi
}

prepare_web_assets() {
  local tag=$1
  local release_dir="$rsi_dir/releases/$tag"
  if [ -f "$release_dir/web.tar.gz" ]; then
    command -v tar >/dev/null 2>&1 || die_refuse "required tool not found in PATH: tar"
    local extract_tmp="$rsi_dir/.web-extract-${tag}.$$"
    rm -rf -- "$extract_tmp"
    mkdir -m 0755 -p "$extract_tmp"
    if ! tar --no-same-owner --no-same-permissions -xzf "$release_dir/web.tar.gz" -C "$extract_tmp"; then
      chmod -R u+rwX "$extract_tmp" 2>/dev/null || true
      rm -rf -- "$extract_tmp"
      die_refuse "failed to extract $release_dir/web.tar.gz"
    fi
    # Explicitly strip setuid/setgid and normalize assets before post-extract verification.
    chmod -R u-s,g-s "$extract_tmp" 2>/dev/null || true
    if [ -n "$(find "$extract_tmp" -type l -print -quit 2>/dev/null)" ] ||
       [ -n "$(find "$extract_tmp" ! -type f ! -type d -print -quit 2>/dev/null)" ] ||
       [ -n "$(find "$extract_tmp" -type f -links +1 -print -quit 2>/dev/null)" ] ||
       [ -n "$(find "$extract_tmp" -perm /6000 -print -quit 2>/dev/null)" ]; then
      chmod -R u+rwX "$extract_tmp" 2>/dev/null || true
      rm -rf -- "$extract_tmp"
      die_refuse "extracted web.tar.gz failed post-extract symlink/link/mode validation"
    fi
    # Ensure no 0600/0500 permissions linger inside extracted assets or directories.
    chmod -R u+rwX,go+rX,go-w "$extract_tmp"

    local top_count=0 single_child="" child payload_dir
    shopt -s nullglob dotglob
    for child in "$extract_tmp"/*; do
      top_count=$((top_count + 1))
      single_child=$child
    done
    shopt -u nullglob dotglob
    if [ "$top_count" -eq 1 ] && [ -d "$single_child" ] && [ "$(basename -- "$single_child")" = "dist" ]; then
      payload_dir=$single_child
    else
      payload_dir=$extract_tmp
    fi

    mkdir -m 0755 -p "$rsi_dir/web-extracted"
    local dest="$rsi_dir/web-extracted/$tag"
    local prev_dest="$rsi_dir/web-extracted/.${tag}.old.$$"
    rm -rf -- "$prev_dest"
    if [ -e "$dest" ] || [ -L "$dest" ]; then
      mv -Tf -- "$dest" "$prev_dest" 2>/dev/null || mv -- "$dest" "$prev_dest"
    fi
    mv -T -- "$payload_dir" "$dest"
    chmod -R u-s,g-s,u+rwX,go+rX,go-w "$dest"
    rm -rf -- "$extract_tmp" "$prev_dest" 2>/dev/null || true
  elif [ -d "$release_dir/web" ]; then
    chmod -R u-s,g-s,u+rwX,go+rX,go-w "$release_dir/web"
  fi
}

list_verified_release_bins() {
  local release_dir=$1
  local sums_file="$release_dir/SHA256SUMS"
  [ -f "$sums_file" ] && [ ! -L "$sums_file" ] || return 1
  local -A listed_bins=()
  local line rel
  while IFS= read -r line || [ -n "$line" ]; do
    [[ "$line" != *$'\r' ]] || continue
    [[ "$line" =~ ^[[:space:]]*$ ]] && continue
    [[ "$line" =~ ^[[:space:]]*# ]] && continue
    [[ "$line" =~ ^([0-9a-fA-F]{64})\ ([ \*])(.+)$ ]] || continue
    rel=${BASH_REMATCH[3]}
    while [[ "$rel" == ./* ]]; do
      rel=${rel#./}
    done
    case "$rel" in
      "" | . | .. | */* | SHA256SUMS | web.tar.gz | .*) continue ;;
    esac
    if [ -z "${listed_bins[$rel]+x}" ] &&
       [ -f "$release_dir/$rel" ] && [ ! -L "$release_dir/$rel" ] && [ -x "$release_dir/$rel" ]; then
      listed_bins["$rel"]=1
      printf '%s\n' "$rel"
    fi
  done <"$sums_file"
}

activate_release_links() {
  local tag=$1 update_previous=${2:-1}
  local release_dir="$rsi_dir/releases/$tag"
  [ -d "$release_dir" ] || return 1

  local verified_bins
  verified_bins=$(list_verified_release_bins "$release_dir") || return 1

  if [ "$update_previous" -eq 1 ]; then
    local cur_tag
    cur_tag=$(link_release_tag "$rsi_dir/current")
    if [ -n "$cur_tag" ] && [ "$cur_tag" != "$tag" ] && [ -d "$rsi_dir/releases/$cur_tag" ]; then
      atomic_symlink "releases/$cur_tag" "$rsi_dir/previous"
    fi
  fi

  atomic_symlink "releases/$tag" "$rsi_dir/current"

  mkdir -p "$rsi_dir/bin"
  local -A release_bins=()
  local f base
  while IFS= read -r base; do
    [ -n "$base" ] || continue
    release_bins["$base"]=1
    atomic_symlink "../current/$base" "$rsi_dir/bin/$base"
  done <<<"$verified_bins"

  shopt -s nullglob
  for f in "$rsi_dir/bin"/*; do
    base=$(basename -- "$f")
    if [ -L "$f" ] && [ -z "${release_bins[$base]+x}" ]; then
      # Remove stale symlinks pointing at ../current/<bin> when switching to a release without that binary.
      case "$(readlink -- "$f" || true)" in
        "../current/$base") rm -f -- "$f" ;;
      esac
    fi
  done
  shopt -u nullglob

  if [ ! -L "$rsi_dir/web" ] && [ -e "$rsi_dir/web" ]; then
    chmod -R u+rwX "$rsi_dir/web" 2>/dev/null || true
    rm -rf -- "$rsi_dir/web.pre-symlink"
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

file_mtime_epoch() {
  local p=$1
  stat -c %Y -- "$p" 2>/dev/null || stat -f %m -- "$p" 2>/dev/null || printf '0'
}

prune_unretained_subdir() {
  local subdir=$1 out_var=$2
  [ -d "$subdir" ] && [ ! -L "$subdir" ] || return 0
  local sub_real entry base entry_real
  sub_real=$(readlink -f -- "$subdir") || return 0
  shopt -s nullglob dotglob
  for entry in "$subdir"/*; do
    base=$(basename -- "$entry")
    case "$base" in . | .. | .*) continue ;; esac
    [ ! -L "$entry" ] && [ -d "$entry" ] || continue
    validate_release_tag "$base" || continue
    [ -z "${retained[$base]+x}" ] || continue
    entry_real=$(readlink -f -- "$entry") || continue
    if [ "$entry_real" = "$sub_real/$base" ]; then
      chmod -R u+rwX -- "$entry" 2>/dev/null || true
      if rm -rf -- "$entry" && [ -n "$out_var" ]; then
        eval "${out_var}+=(\"\$base\")"
      fi
    fi
  done
  shopt -u nullglob dotglob
}

prune_old_releases() {
  local keep_releases=3 pre_retention_secs=1209600
  local releases_dir="$rsi_dir/releases"
  [ -d "$releases_dir" ] && [ ! -L "$releases_dir" ] || return 0

  local -A retained=()
  local tag cur_s prev_s
  cur_s=$(link_release_tag "$rsi_dir/current")
  prev_s=$(link_release_tag "$rsi_dir/previous")
  for tag in "$cur_s" "$prev_s" "${1-}" "${2-}"; do
    [ -n "$tag" ] && validate_release_tag "$tag" && retained["$tag"]=1
  done

  local state_file="$rsi_dir/upgrade-state.json"
  if [ -e "$state_file" ]; then
    local state_tags=""
    if ! state_tags=$(jq -r '.current_version // empty, .previous_version // empty, .target_version // empty' "$state_file" 2>/dev/null); then
      warn "unreadable upgrade-state.json; skipping post-upgrade release prune"
      return 0
    fi
    while IFS= read -r tag; do
      [ -n "$tag" ] && validate_release_tag "$tag" && retained["$tag"]=1
    done <<<"$state_tags"
  fi

  local now_ep entry base mt sorted_lines
  now_ep=$(now_epoch)
  local -a rows=()
  shopt -s nullglob dotglob
  for entry in "$releases_dir"/*; do
    base=$(basename -- "$entry")
    case "$base" in . | .. | .*) continue ;; esac
    [ ! -L "$entry" ] && [ -d "$entry" ] || continue
    validate_release_tag "$base" || continue
    mt=$(file_mtime_epoch "$entry")
    [[ "$mt" =~ ^[0-9]+$ ]] || mt=0
    rows+=("${mt}"$'\t'"${base}")
  done
  shopt -u nullglob dotglob
  [ "${#rows[@]}" -gt 0 ] || return 0

  sorted_lines=$(printf '%s\n' "${rows[@]}" | LC_ALL=C sort -t$'\t' -k1,1nr -k2,2r)
  local idx=0
  while IFS=$'\t' read -r mt base; do
    [ -n "$base" ] || continue
    if [ "$idx" -lt "$keep_releases" ] || { [[ "$base" == pre-upgrade-* ]] && [ $((now_ep - mt)) -le "$pre_retention_secs" ]; }; then
      retained["$base"]=1
    fi
    idx=$((idx + 1))
  done <<<"$sorted_lines"

  local -a pruned_tags=()
  prune_unretained_subdir "$releases_dir" pruned_tags
  prune_unretained_subdir "$rsi_dir/web-extracted" ""

  if [ "${#pruned_tags[@]}" -gt 0 ]; then
    say "pruned ${#pruned_tags[@]} old release(s): ${pruned_tags[*]}"
  fi
}

bootstrap_legacy_live_release() {
  local out_var=$1
  if [ -e "$rsi_dir/current" ] && [ ! -L "$rsi_dir/current" ]; then
    die_refuse "$rsi_dir/current exists and is not a symlink"
  fi

  local need_adopt=0 cur_is_link=0
  if [ ! -L "$rsi_dir/current" ]; then
    need_adopt=1
  else
    cur_is_link=1
    if [ -f "$rsi_dir/bin/spawn" ] && [ ! -L "$rsi_dir/bin/spawn" ]; then
      # Live layout was updated outside releases/ (e.g., deploy.sh install_build).
      need_adopt=1
    fi
  fi
  [ "$need_adopt" -eq 1 ] || return 0

  local -a live_bins=()
  local f base has_live_web=0
  if [ -d "$rsi_dir/bin" ]; then
    shopt -s nullglob
    for f in "$rsi_dir/bin"/*; do
      base=$(basename -- "$f")
      case "$base" in
        *.staged | *.prev | *.tmp.* | .*) continue ;;
      esac
      if [ -f "$f" ] && [ -x "$f" ] && { [ "$cur_is_link" -eq 1 ] || [ ! -L "$f" ]; }; then
        live_bins+=("$f")
      fi
    done
    shopt -u nullglob
  fi
  if [ -d "$rsi_dir/web" ] && { [ "$cur_is_link" -eq 1 ] || [ ! -L "$rsi_dir/web" ]; }; then
    has_live_web=1
  fi

  if [ "${#live_bins[@]}" -eq 0 ] && [ "$has_live_web" -eq 0 ]; then
    return 0
  fi
  if [ "${#live_bins[@]}" -eq 0 ]; then
    die_refuse "cannot snapshot legacy layout without executable binaries under $rsi_dir/bin"
  fi

  local stamp base_tag snap_tag seq=0
  stamp=$(compact_utc_from_epoch "$(now_epoch)")
  base_tag="pre-upgrade-${stamp}"
  snap_tag=$base_tag
  while [ -e "$rsi_dir/releases/$snap_tag" ]; do
    seq=$((seq + 1))
    snap_tag="${base_tag}-${seq}"
  done

  mkdir -p "$rsi_dir/releases"
  local snap_tmp="$rsi_dir/releases/.${snap_tag}.tmp.$$"
  rm -rf -- "$snap_tmp"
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
  if ! (
    cd "$snap_tmp"
    find . -type f ! -name 'SHA256SUMS' | sed 's#^\./##' | LC_ALL=C sort | xargs -r sha256sum >SHA256SUMS
  ); then
    chmod -R u+rwX "$snap_tmp" 2>/dev/null || true
    rm -rf -- "$snap_tmp"
    die_refuse "failed to generate SHA256SUMS for legacy snapshot $snap_tag"
  fi

  mv -T -- "$snap_tmp" "$rsi_dir/releases/$snap_tag"
  atomic_symlink "releases/$snap_tag" "$rsi_dir/current"
  say "adopted existing non-symlink live layout into releases/$snap_tag"
  eval "$out_var=\"\$snap_tag\""
}

json_array_from_args() {
  if [ "$#" -eq 0 ]; then
    printf '[]'
  else
    printf '%s\n' "$@" | jq -R . | jq -s .
  fi
}

write_upgrade_state() {
  local status=$1 role_val=$2 cur_ver=$3 prev_ver=$4 started_iso=$5 started_ep=$6
  local watch_until=$7 consec_fail=$8 rb_from=$9 reason_raw=${10}
  local now_ep now_iso clean_reason units_json tmp
  now_ep=$(now_epoch)
  now_iso=$(iso_from_epoch "$now_ep")
  clean_reason=$(sanitize_text "$reason_raw")
  units_json=$(json_array_from_args ${STATE_UNITS[@]+"${STATE_UNITS[@]}"})
  current_update_id
  tmp="$rsi_dir/.upgrade-state.json.tmp.$$"
  jq -n \
    --argjson schema_version 1 \
    --arg update_id "$update_id" \
    --arg status "$status" \
    --arg role "$role_val" \
    --arg current_version "$cur_ver" \
    --arg previous_version "$prev_ver" \
    --arg started_at "$started_iso" \
    --argjson started_at_epoch "$started_ep" \
    --arg updated_at "$now_iso" \
    --argjson updated_at_epoch "$now_ep" \
    --argjson watch_window_until "$watch_until" \
    --argjson consecutive_failures "$consec_fail" \
    --arg rolled_back_from "$rb_from" \
    --argjson units "$units_json" \
    --arg reason "$clean_reason" \
    '{
      schema_version: $schema_version,
      update_id: $update_id,
      status: $status,
      role: $role,
      current_version: $current_version,
      previous_version: $previous_version,
      started_at: $started_at,
      started_at_epoch: $started_at_epoch,
      updated_at: $updated_at,
      updated_at_epoch: $updated_at_epoch,
      watch_window_until: $watch_window_until,
      consecutive_failures: $consecutive_failures,
      rolled_back_from: $rolled_back_from,
      units: $units,
      reason: $reason
    }' >"$tmp"
  chmod 0644 "$tmp"
  mv -f -- "$tmp" "$rsi_dir/upgrade-state.json"
}

append_upgrade_audit() {
  local actor=$1 event=$2 role_val=$3 from_ver=$4 to_ver=$5 reason_raw=$6
  local now_ep now_iso clean_reason
  now_ep=$(now_epoch)
  now_iso=$(iso_from_epoch "$now_ep")
  clean_reason=$(sanitize_text "$reason_raw")
  current_update_id
  jq -cn \
    --arg update_id "$update_id" \
    --arg timestamp "$now_iso" \
    --argjson timestamp_epoch "$now_ep" \
    --arg actor "$actor" \
    --arg event "$event" \
    --arg role "$role_val" \
    --arg from_version "$from_ver" \
    --arg to_version "$to_ver" \
    --arg reason "$clean_reason" \
    '{
      update_id: $update_id,
      timestamp: $timestamp,
      timestamp_epoch: $timestamp_epoch,
      actor: $actor,
      event: $event,
      role: $role,
      from_version: $from_version,
      to_version: $to_version,
      reason: $reason
    }' >>"$rsi_dir/upgrade-audit.jsonl"
}

# current_update_id: keeps this run's update_id; a run that has none (the
# watchdog, acting on the upgrade it watches) takes the one recorded in
# upgrade-state.json.
current_update_id() {
  [ -z "$update_id" ] || return 0
  update_id=$(jq -r '.update_id // empty' "$rsi_dir/upgrade-state.json" 2>/dev/null) || update_id=""
}

new_update_id() {
  local rand
  rand=$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')
  printf 'upd-%s-%s\n' "$(compact_utc_from_epoch "$(now_epoch)")" "$rand"
}

# self_cgroup_path: this process's cgroup (the unified hierarchy's, else
# the v1 name=systemd one); empty when unknown.
self_cgroup_path() {
  local line path=""
  [ -r /proc/self/cgroup ] || return 0
  while IFS= read -r line; do
    case $line in 0::* | *:name=systemd:*) path=${line#*:*:} ;; esac
  done </proc/self/cgroup
  printf '%s\n' "$path"
}

# self_hosting_unit <unit>...: prints the first of the units whose cgroup
# this process runs in (at or under its ControlGroup), so its restart would
# kill this run; fails when none.
self_hosting_unit() {
  local self_cg unit cg
  local -a sysctl_arr=()
  self_cg=$(self_cgroup_path)
  [ -n "$self_cg" ] || return 1
  split_cmd_array "$systemctl_cmd" sysctl_arr
  for unit in "$@"; do
    cg=$("${sysctl_arr[@]}" show -p ControlGroup --value "$unit" 2>/dev/null) || cg=""
    if [ -n "$cg" ] && { [ "$self_cg" = "$cg" ] || [ "${self_cg#"$cg"/}" != "$self_cg" ]; }; then
      printf '%s\n' "$unit"
      return 0
    fi
  done
  return 1
}

# handoff_if_self_hosted <unit>... -- <arg>...: when this run lives inside
# one of the units, re-runs the script with the same arguments and this
# update_id in a transient unit and exits with its status (never returns);
# otherwise returns.
handoff_if_self_hosted() {
  local -a candidates=() run_arr=() env_args=()
  while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do
    candidates+=("$1")
    shift
  done
  shift
  local host_unit
  host_unit=$(self_hosting_unit ${candidates[@]+"${candidates[@]}"}) || return 0
  local transient="spawn-self-upgrade-$update_id" log_dir="$rsi_dir/upgrade-logs" name
  mkdir -p -- "$log_dir"
  split_cmd_array "$systemd_run_cmd" run_arr
  local -a names=()
  mapfile -t names < <(compgen -e | grep '^SPAWN_' || true)
  for name in HOME PATH TMPDIR XDG_CONFIG_HOME XDG_RUNTIME_DIR ${names[@]+"${names[@]}"}; do
    [ -z "${!name+x}" ] || env_args+=("--setenv=$name")
  done
  say "impact: running inside $host_unit, which this run restarts: handing off to transient unit $transient (log: $log_dir/$update_id.log)"
  exec "${run_arr[@]}" --collect --wait --quiet --unit "$transient" \
    -p "StandardOutput=append:$log_dir/$update_id.log" -p "StandardError=append:$log_dir/$update_id.log" \
    ${env_args[@]+"${env_args[@]}"} -- bash "$(readlink -f -- "${BASH_SOURCE[0]}")" "$@" --update-id "$update_id"
}

# canonical_unit_name <name>: <name> as systemd names the unit: one
# without a unit-type suffix is a service (systemctl reads spawn-serve as
# spawn-serve.service). Selection, health checks and rollback-stopped-units
# all compare these.
canonical_unit_name() {
  case $1 in
  *.service | *.socket | *.path | *.timer | *.target | *.mount | *.automount | *.swap | *.slice | *.scope | *.device)
    printf '%s\n' "$1"
    ;;
  *) printf '%s.service\n' "$1" ;;
  esac
}

resolve_units_for_role() {
  local target_role=$1 out_name=$2 mode=${3:-active}
  local -a sysctl_arr=() raw_units=() resolved=()
  split_cmd_array "$systemctl_cmd" sysctl_arr

  local csv
  if [ "$units_set" -eq 1 ]; then
    csv=$units_csv
  elif [ "$target_role" = "control-plane" ]; then
    csv=$control_units_default
  elif [ "$target_role" = "unified" ]; then
    csv=$unified_units_default
  else
    csv=$worker_units_default
  fi

  local item load_state
  IFS=',' read -r -a raw_units <<<"$csv"
  for item in "${raw_units[@]}"; do
    item=${item#"${item%%[![:space:]]*}"}
    item=${item%"${item##*[![:space:]]}"}
    [ -n "$item" ] || continue
    item=$(canonical_unit_name "$item")
    ! unit_list_has "$item" ${resolved[@]+"${resolved[@]}"} || continue
    if [ "$mode" = "active" ]; then
      # Only manage currently active units; never start units intentionally
      # stopped by the operator (a unit a rollback of this role left down
      # is not one: rollback-stopped-units).
      if ! "${sysctl_arr[@]}" is-active --quiet "$item" 2>/dev/null && ! unit_needs_recovery "$target_role" "$item"; then
        continue
      fi
    elif [ "$units_set" -eq 0 ]; then
      load_state=$("${sysctl_arr[@]}" show -p LoadState --value "$item" 2>/dev/null || true)
      if [ "$load_state" = "not-found" ]; then
        continue
      fi
    fi
    resolved+=("$item")
  done
  if [ "${#resolved[@]}" -eq 0 ]; then
    eval "$out_name=()"
  else
    eval "$out_name=(\"\${resolved[@]}\")"
  fi
}

assert_units_db_blind() {
  [ "$db_blind" -eq 1 ] || return 0
  if role_has_control_plane "$role" && [ "$skip_init_db" -eq 0 ]; then
    die_refuse "--db-blind refuses $role upgrade unless --skip-init-db is set"
  fi

  local -a sysctl_arr=()
  split_cmd_array "$systemctl_cmd" sysctl_arr
  local unit exec_pre frag_path dropins path file_lines
  for unit in "$@"; do
    if ! exec_pre=$("${sysctl_arr[@]}" show -p ExecStartPre --value "$unit" 2>/dev/null); then
      die_refuse "--db-blind failed to inspect ExecStartPre for $unit"
    fi
    frag_path=$("${sysctl_arr[@]}" show -p FragmentPath --value "$unit" 2>/dev/null || true)
    dropins=$("${sysctl_arr[@]}" show -p DropInPaths --value "$unit" 2>/dev/null || true)
    file_lines=""
    for path in $frag_path $dropins; do
      if [ -n "$path" ] && [ -f "$path" ]; then
        file_lines+=$'\n'$(grep -E '^[[:space:]]*ExecStartPre[[:space:]]*=' "$path" 2>/dev/null || true)
      fi
    done
    if printf '%s\n%s\n' "$exec_pre" "$file_lines" |
       grep -Eq '(^|[^A-Za-z0-9_-])init-db([^A-Za-z0-9_-]|$)'; then
      die_refuse "--db-blind refuses $unit: ExecStartPre invokes init-db"
    fi
  done
}

unit_is_cleanly_stopped() {
  local unit=$1
  local -a sysctl_arr=()
  split_cmd_array "$systemctl_cmd" sysctl_arr
  local active_state sub_state result
  active_state=$("${sysctl_arr[@]}" show -p ActiveState --value "$unit" 2>/dev/null || echo "")
  sub_state=$("${sysctl_arr[@]}" show -p SubState --value "$unit" 2>/dev/null || echo "")
  result=$("${sysctl_arr[@]}" show -p Result --value "$unit" 2>/dev/null || echo "")
  [ "$active_state" = "inactive" ] && [ "$sub_state" = "dead" ] && [ "$result" = "success" ]
}

# rollback-stopped-units in the RSI dir: the units a rollback stopped (with
# their socket or watcher) and has not yet brought back verified healthy,
# one `<role> <state> <unit>` line each: the role of the run (control-plane,
# worker-node, or unified), the unit's canonical name (canonical_unit_name), and
#   stopping   the rollback is about to stop it (written before its stop),
#              or its stop failed and its outcome is unknown: left by a
#              run killed during that stop, or by a failed stop call after
#              which the unit's ActiveState could not be read (or could
#              not be read before it). Down from that stop while the unit
#              does not run (systemd finishes a stop job its client
#              abandoned), so brought back; running, the stop never took
#              effect, and the line is dropped
#              (settle_rollback_stopped_units).
#   stopped    stopped by the rollback, its restart not yet done (or
#              failed): still down from the rollback's own stop, inactive,
#              dead and successful as an owner's stop leaves it, so always
#              brought back (unit_needs_recovery). A stop call that fails
#              records this only when the unit ran before the call and,
#              read again after it, no longer runs: its stop took effect
#              though the call failed (another unit named in it did not
#              stop). A unit that did not run before the call (crashed,
#              say), or still runs after it, gets back the line it had
#              before (none, restarted or stopped). Found running by a
#              later run (its owner started it), it is an ordinary unit
#              again: recorded restarted (settle_rollback_stopped_units).
#   restarted  restarted, after a rollback stopped it, by a rollback or an
#              upgrade that then failed (or was killed) before verifying
#              it, or started by its owner since: from then on an ordinary unit, active (selected as any
#              other), crashed (brought back) or stopped cleanly, which is
#              its owner's stop (left stopped, and the line dropped:
#              settle_rollback_stopped_units).
# A run reads and changes only its own role's lines: a worker-node run never
# restarts, nor removes, a control-plane unit recorded here, nor the other
# way round. A rollback or an upgrade that succeeds removes only the units
# it restarted and verified healthy. Written whole (a temporary file, then
# mv -f) under self-upgrade.lock, mode 0644; removed once empty. A line of
# any other shape is ignored (and dropped at the next write).
rollback_stopped_file() { printf '%s/rollback-stopped-units\n' "$rsi_dir"; }

# read_rollback_stopped_entries <out-array>: the record's lines, each
# `<role> <state> <unit>` with the unit canonical, one per role and unit
# (the last line wins).
read_rollback_stopped_entries() {
  local f r st u extra e
  local -a found=() kept=()
  f=$(rollback_stopped_file)
  if [ -f "$f" ]; then
    while IFS=' ' read -r r st u extra || [ -n "$r" ]; do
      case $r in control-plane | worker-node | unified) ;; *) continue ;; esac
      case $st in stopping | stopped | restarted) ;; *) continue ;; esac
      if [ -z "$u" ] || [ -n "$extra" ]; then continue; fi
      u=$(canonical_unit_name "$u")
      kept=()
      for e in ${found[@]+"${found[@]}"}; do
        [ "${e%% *} ${e##* }" = "$r $u" ] || kept+=("$e")
      done
      found=(${kept[@]+"${kept[@]}"} "$r $st $u")
    done <"$f"
  fi
  eval "$1=(\${found[@]+\"\${found[@]}\"})"
}

# write_rollback_stopped_entries <entry>...: the record, exactly these
# lines (removed when none).
write_rollback_stopped_entries() {
  local f tmp
  f=$(rollback_stopped_file)
  if [ "$#" -eq 0 ]; then
    rm -f -- "$f"
    return
  fi
  tmp=$(mktemp "$rsi_dir/.rollback-stopped-units.XXXXXX") || return 1
  if ! printf '%s\n' "$@" >"$tmp" || ! chmod 0644 "$tmp" || ! mv -f -- "$tmp" "$f"; then
    rm -f -- "$tmp"
    return 1
  fi
}

# rollback_stopped_state <role> <unit>: prints the unit's recorded state
# for <role>; fails when it has none.
rollback_stopped_state() {
  local e u
  local -a entries=()
  u=$(canonical_unit_name "$2")
  read_rollback_stopped_entries entries
  for e in ${entries[@]+"${entries[@]}"}; do
    if [ "${e%% *} ${e##* }" = "$1 $u" ]; then
      e=${e#* }
      printf '%s\n' "${e%% *}"
      return 0
    fi
  done
  return 1
}

# set_rollback_stopped_state <role> <unit> <state>
set_rollback_stopped_state() {
  local e u
  local -a entries=() kept=()
  u=$(canonical_unit_name "$2")
  read_rollback_stopped_entries entries
  for e in ${entries[@]+"${entries[@]}"}; do
    [ "${e%% *} ${e##* }" = "$1 $u" ] || kept+=("$e")
  done
  write_rollback_stopped_entries ${kept[@]+"${kept[@]}"} "$1 $3 $u"
}

# unmark_rollback_stopped_units <role> <unit>...: the record without these
# units' <role> lines; every other line stays.
unmark_rollback_stopped_units() {
  local role=$1 e u
  shift
  local -a entries=() kept=() drop=()
  for u in "$@"; do drop+=("$(canonical_unit_name "$u")"); done
  read_rollback_stopped_entries entries
  [ "${#entries[@]}" -gt 0 ] || return 0
  for e in "${entries[@]}"; do
    if [ "${e%% *}" = "$role" ] && unit_list_has "${e##* }" ${drop[@]+"${drop[@]}"}; then
      continue
    fi
    kept+=("$e")
  done
  [ "${#kept[@]}" -ne "${#entries[@]}" ] || return 0
  write_rollback_stopped_entries ${kept[@]+"${kept[@]}"}
}

# unit_run_state <unit>: prints `runs` (ActiveState active, activating or
# reloading), `down` (any other ActiveState) or `unknown` (the query fails
# or answers nothing).
unit_run_state() {
  local st
  local -a sysctl_arr=()
  split_cmd_array "$systemctl_cmd" sysctl_arr
  if ! st=$("${sysctl_arr[@]}" show -p ActiveState --value "$1" 2>/dev/null); then
    st=""
  fi
  case $st in
  active | activating | reloading) echo runs ;;
  "") echo unknown ;;
  *) echo down ;;
  esac
}

# unit_runs <unit>: whether it runs (unit_run_state; a query that fails
# answers no).
unit_runs() { [ "$(unit_run_state "$1")" = runs ]; }

# unit_recorded_down <role> <unit>: whether <unit> is recorded down from a
# rollback's own stop: stopped, or stopping (a unit that runs is selected
# anyway, and settle_rollback_stopped_units drops its stopping line).
unit_recorded_down() {
  case $(rollback_stopped_state "$1" "$2") in
  stopped | stopping) return 0 ;;
  *) return 1 ;;
  esac
}

# unit_needs_recovery <role> <unit>: whether the record says a run of
# <role> must bring <unit> back: down from a rollback's own stop
# (unit_recorded_down), or recorded restarted and not stopped cleanly
# since (crashed, say).
unit_needs_recovery() {
  unit_recorded_down "$1" "$2" && return 0
  [ "$(rollback_stopped_state "$1" "$2")" = restarted ] && ! unit_is_cleanly_stopped "$2"
}

# settle_rollback_stopped_units <role>: drop <role>'s lines no run acts on:
# a unit restarted since a rollback stopped it, stopped cleanly since (its
# owner's stop, which no run overrides), and a unit recorded stopping that
# runs (that stop never took effect). A unit recorded stopped that runs
# (its owner started it) is no longer down from the rollback's stop: it is
# recorded restarted, an ordinary unit again.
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
    fi
    if [ "$e" = "$1 stopping $u" ] && unit_runs "$u"; then
      say "rollback-stopped-units: $u runs; the rollback's stop of it never took effect"
      continue
    fi
    if [ "$e" = "$1 stopped $u" ] && unit_runs "$u"; then
      say "rollback-stopped-units: $u runs again since a rollback stopped it; recorded restarted, an ordinary unit"
      kept+=("$1 restarted $u")
      continue
    fi
    kept+=("$e")
  done
  [ "${kept[*]-}" != "${entries[*]}" ] || return 0
  write_rollback_stopped_entries ${kept[@]+"${kept[@]}"}
}

# restore_rollback_stopped_state <role> <unit> <state>: the unit's <role>
# line back to <state>, or no line when <state> is empty.
restore_rollback_stopped_state() {
  if [ -n "$3" ]; then
    set_rollback_stopped_state "$1" "$2" "$3"
  else
    unmark_rollback_stopped_units "$1" "$2"
  fi
}

# add_rollback_stopped_units <role> <array-name>: append the units the
# record says <role> must bring back (unit_needs_recovery) that the array
# lacks (a full run, no --units, brings back the units an earlier rollback
# of its role left down, though a later --units run left them out of
# upgrade-state.json).
add_rollback_stopped_units() {
  local role=$1 e u
  local -a cur=() entries=()
  eval "cur=(\${${2}[@]+\"\${${2}[@]}\"})"
  read_rollback_stopped_entries entries
  for e in ${entries[@]+"${entries[@]}"}; do
    u=${e##* }
    unit_list_has "$u" ${cur[@]+"${cur[@]}"} && continue
    ! unit_needs_recovery "$role" "$u" || cur+=("$u")
  done
  eval "$2=(\${cur[@]+\"\${cur[@]}\"})"
}

# filter_out_cleanly_stopped_units <role> <array-name>: drop the units an
# owner stopped cleanly (inactive, dead, success); a unit down from a
# rollback's own stop (unit_recorded_down) stays.
filter_out_cleanly_stopped_units() {
  local role=$1 arr_name=$2
  local -a orig=() kept=()
  eval "orig=(\${${arr_name}[@]+\"\${${arr_name}[@]}\"})"
  local u
  for u in ${orig[@]+"${orig[@]}"}; do
    if unit_recorded_down "$role" "$u" || ! unit_is_cleanly_stopped "$u"; then
      kept+=("$u")
    fi
  done
  if [ "${#kept[@]}" -eq 0 ]; then
    eval "$arr_name=()"
  else
    eval "$arr_name=(\"\${kept[@]}\")"
  fi
}

# restart_units <role> <unit>...: restart each <unit>; one recorded for
# <role> (rollback-stopped-units) is recorded restarted once its restart
# succeeds, before the next.
restart_units() {
  local role=$1
  shift
  local -a sysctl_arr=()
  split_cmd_array "$systemctl_cmd" sysctl_arr
  local unit
  for unit in "$@"; do
    # Isolate each unit restart from Wants=/Requires= so restarting e.g. spawn-integrate never pulls up an owner-stopped spawn-loop.
    if ! run_without_lock_fd "${sysctl_arr[@]}" restart --job-mode=ignore-requirements "$unit"; then
      LAST_PROBE_REASON="systemctl restart $unit failed"
      return 1
    fi
    if rollback_stopped_state "$role" "$unit" >/dev/null && ! set_rollback_stopped_state "$role" "$unit" restarted; then
      LAST_PROBE_REASON="cannot update $(rollback_stopped_file)"
      return 1
    fi
  done
  return 0
}

# socket_unit_for_service <unit>: the socket unit that can hold <unit>'s
# listener (deploy/systemd/spawn-{serve,node-gateway,core}.socket); fails
# for a unit that has none.
socket_unit_for_service() {
  case $1 in
  spawn-serve.service | spawn-serve) printf 'spawn-serve.socket\n' ;;
  spawn-node-gateway.service | spawn-node-gateway) printf 'spawn-node-gateway.socket\n' ;;
  spawn-core.service | spawn-core) printf 'spawn-core.socket\n' ;;
  *) return 1 ;;
  esac
}

# path_unit_for_service <unit>: the credential watcher that starts <unit>
# when Keep writes its credential (deploy/systemd/spawn-node-gateway.path);
# fails for a unit that has none.
path_unit_for_service() {
  case $1 in
  spawn-node-gateway.service | spawn-node-gateway) printf 'spawn-node-gateway.path\n' ;;
  *) return 1 ;;
  esac
}

# unit_installed_state <unit>: prints its ActiveState and returns 0 when
# systemctl show answers LoadState=loaded; returns 1 when it answers
# not-found or masked (not installed); returns 2 when it cannot tell: the
# query fails, or answers an empty or other LoadState, or no ActiveState.
unit_installed_state() {
  local load active
  local -a sysctl_arr=()
  split_cmd_array "$systemctl_cmd" sysctl_arr
  load=$("${sysctl_arr[@]}" show -p LoadState --value "$1" 2>/dev/null) || return 2
  case $load in
  loaded) ;;
  not-found | masked) return 1 ;;
  *) return 2 ;;
  esac
  active=$("${sysctl_arr[@]}" show -p ActiveState --value "$1" 2>/dev/null) && [ -n "$active" ] || return 2
  printf '%s\n' "$active"
}

# rollback_stop_and_restart_units <prev-tag> <role> <unit>...: bring each <unit>
# back on <prev-tag>, one at a time, so a failure leaves every unit before
# it serving. Where the unit's socket unit is installed (neither not found
# nor masked) and either it, or the unit's credential watcher (installed
# too), is not inactive, the watcher (when not inactive), the socket and
# the unit stop together in one call (never the unit first: a connection
# queued on the socket, or a credential written, in between would start it
# again through Wants=), recorded in rollback-stopped-units first: a
# release older than socket activation binds its listener itself, and
# finds it held by the socket unit; one with it binds itself too when no
# socket is passed. Then the unit restarts with
# --job-mode=ignore-requirements, which does not start the socket again.
# The socket and the watcher stay stopped: a plain
# restart of the unit, a credential written with the watcher started
# again, or a reboot would start the socket again, which the warning says.
# Fails, LAST_PROBE_REASON set, before the unit's restart when its socket
# or watcher cannot be inspected (unit_installed_state 2), and at the first
# stop or restart that fails. Each unit stopped is recorded for <role>:
# stopping before its stop, stopped once it is stopped, restarted once its
# restart succeeds, until the caller removes it once verified healthy
# (unmark_rollback_stopped_units). A stop call that fails records stopped
# only for a unit that ran before it and does not run after it; stopping
# when either reading is unknown and the unit may have gone down; else the
# line the unit had before.
rollback_stop_and_restart_units() {
  local prev_tag=$1 role=$2 unit sock path state stop_sock stop_path rc prev_line ran_before after
  shift 2
  local -a sysctl_arr=() stop=()
  split_cmd_array "$systemctl_cmd" sysctl_arr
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
      prev_line=$(rollback_stopped_state "$role" "$unit") || prev_line=""
      ran_before=$(unit_run_state "$unit")
      if ! set_rollback_stopped_state "$role" "$unit" stopping; then
        LAST_PROBE_REASON="cannot record $unit in $(rollback_stopped_file)"
        return 1
      fi
      if [ "$stop_path" = 1 ]; then
        warn "rollback: stopping $path and $sock with $unit so $prev_tag can bind its listener itself; both stay stopped: a credential written while $path watches, a plain restart of $unit (Wants=$sock) or a reboot starts $sock again, which a release older than socket activation cannot share: mask $sock until a release that takes the socket is back, then start $path again (deploy/systemd/README.md, \"Socket activation\"), or hand $sock the port again now if $prev_tag takes it"
      else
        warn "rollback: stopping $sock with $unit so $prev_tag can bind its listener itself; $sock stays stopped, but a plain restart of $unit (Wants=$sock) or a reboot starts it again, which a release older than socket activation cannot share: mask it until a release that takes the socket is back (deploy/systemd/README.md, \"Socket activation\"), or hand it the port again now if $prev_tag takes it"
      fi
      if ! run_without_lock_fd "${sysctl_arr[@]}" stop "${stop[@]}"; then
        LAST_PROBE_REASON="systemctl stop ${stop[*]} failed"
        # Down from this stop only if it ran before and does not now; not
        # running before (crashed, say), or running still, the stop did
        # not bring it down: its line as it was. Unknown either way: left
        # stopping, for the next run to settle from a fresh ActiveState.
        after=unknown
        [ "$ran_before" = down ] || after=$(unit_run_state "$unit")
        if [ "$ran_before" = down ] || [ "$after" = runs ]; then
          restore_rollback_stopped_state "$role" "$unit" "$prev_line" || LAST_PROBE_REASON+="; cannot update $(rollback_stopped_file)"
        elif [ "$ran_before" = runs ] && [ "$after" = down ]; then
          set_rollback_stopped_state "$role" "$unit" stopped || LAST_PROBE_REASON+="; cannot update $(rollback_stopped_file)"
        fi
        return 1
      fi
      if ! set_rollback_stopped_state "$role" "$unit" stopped; then
        LAST_PROBE_REASON="cannot record $unit in $(rollback_stopped_file)"
        return 1
      fi
    fi
    # Isolated from Wants=/Requires=: restarting e.g. spawn-integrate never
    # pulls up an owner-stopped spawn-loop, nor a unit its stopped socket.
    if ! run_without_lock_fd "${sysctl_arr[@]}" restart --job-mode=ignore-requirements "$unit"; then
      LAST_PROBE_REASON="systemctl restart $unit failed"
      return 1
    fi
    # Recorded (now, or by an earlier attempt): no longer down from a
    # rollback's stop.
    if rollback_stopped_state "$role" "$unit" >/dev/null && ! set_rollback_stopped_state "$role" "$unit" restarted; then
      LAST_PROBE_REASON="cannot update $(rollback_stopped_file)"
      return 1
    fi
  done
  return 0
}

unit_is_healthy() {
  local unit=$1
  local -a sysctl_arr=()
  split_cmd_array "$systemctl_cmd" sysctl_arr
  if ! "${sysctl_arr[@]}" is-active --quiet "$unit"; then
    LAST_PROBE_REASON="unit $unit is not active"
    return 1
  fi
  local active_state sub_state nrestarts
  active_state=$("${sysctl_arr[@]}" show -p ActiveState --value "$unit" 2>/dev/null || echo "")
  if [ "$active_state" != "active" ]; then
    LAST_PROBE_REASON="unit $unit ActiveState=${active_state:-unknown} (expected active)"
    return 1
  fi
  sub_state=$("${sysctl_arr[@]}" show -p SubState --value "$unit" 2>/dev/null || echo "")
  if [ "$sub_state" != "running" ]; then
    LAST_PROBE_REASON="unit $unit SubState=${sub_state:-unknown} (expected running)"
    return 1
  fi
  nrestarts=$("${sysctl_arr[@]}" show -p NRestarts --value "$unit" 2>/dev/null || echo "")
  if [[ ! "$nrestarts" =~ ^[0-9]+$ ]] || [ "$nrestarts" -ne 0 ]; then
    LAST_PROBE_REASON="unit $unit NRestarts=${nrestarts:-unknown} (expected 0)"
    return 1
  fi
  return 0
}

http_probe() {
  local label=$1 url=$2 expect_csv=$3
  if [ "$url" = "off" ] || [ -z "$url" ]; then
    return 0
  fi
  local -a curl_arr=()
  split_cmd_array "$curl_cmd" curl_arr
  local code
  if ! code=$(run_without_lock_fd "${curl_arr[@]}" -sS -o /dev/null -w '%{http_code}' \
    --connect-timeout "$probe_timeout" --max-time "$probe_timeout" "$url" 2>/dev/null); then
    LAST_PROBE_REASON="$label HTTP probe failed at $url"
    return 1
  fi
  if [[ ",$expect_csv," != *",$code,"* ]]; then
    LAST_PROBE_REASON="$label returned HTTP $code at $url (expected one of $expect_csv)"
    return 1
  fi
  return 0
}

# load_serve_token: print the configured serve bearer token to stdout so a
# caller can capture it into a shell variable. The token is never logged,
# echoed by a helper, sourced from an env file, or passed as a CLI argument.
# Precedence: inline SPAWN_SERVE_TOKEN, then --serve-token-file /
# SPAWN_SERVE_TOKEN_FILE. A token file may be a raw token or a spawn.env-style
# KEY=value file; only SPAWN_SERVE_TOKEN is extracted (grep/parse, never
# `source`, so a planted command in the env file cannot execute).
load_serve_token() {
  local tok="" line=""
  if [ -n "${serve_token:-}" ]; then
    # The accessor's stdout is always captured by feature_http_get into the
    # curl stdin config; it is never written to a log or the terminal.
    printf '%s' "$serve_token" # credential-print: ok captured by feature_http_get command substitution and sent via curl -K - stdin, never logged
    return 0
  fi
  local f=${serve_token_file:-}
  [ -n "$f" ] || return 0
  # Strict regular-file check: a symlink (including a dangling one) is refused.
  [ -f "$f" ] && [ ! -L "$f" ] || return 0
  line=$(grep -E '^[[:space:]]*(export[[:space:]]+)?SPAWN_SERVE_TOKEN[[:space:]]*=' "$f" 2>/dev/null | tail -n 1 || true)
  if [ -n "$line" ]; then
    tok=${line#*=}
    tok=${tok%$'\r'}
    # Trim surrounding whitespace.
    tok=${tok#"${tok%%[![:space:]]*}"}
    tok=${tok%"${tok##*[![:space:]]}"}
    # Strip one matching pair of surrounding quotes.
    case "$tok" in
      \"*\") tok=${tok#\"}; tok=${tok%\"} ;;
      \'*\') tok=${tok#\'} ; tok=${tok%\'} ;;
    esac
  else
    # No SPAWN_SERVE_TOKEN assignment: treat the whole file as a raw token.
    tok=$(tr -d '\r\n' <"$f")
  fi
  printf '%s' "$tok"
}

# feature_contract_enabled: the opt-in gate is on for an explicit flag/env, or
# whenever a token source is configured (an authenticated contract check is
# then expected). Defaults off so every existing caller is unchanged.
feature_contract_enabled() {
  [ "${verify_feature_contract:-0}" = "1" ] ||
    [ -n "${serve_token_file:-}" ] || [ -n "${serve_token:-}" ]
}

# read_feature_landings_head <tag>: print the release's feature-landings.json
# `.head` only when the file is a non-empty regular non-symlink and the head is
# exactly 40 lowercase hex; otherwise print nothing and return 1.
read_feature_landings_head() {
  local tag=$1 f head
  validate_release_tag "$tag" || return 1
  f="$rsi_dir/releases/$tag/feature-landings.json"
  [ -f "$f" ] && [ ! -L "$f" ] && [ -s "$f" ] || return 1
  head=$(jq -r '.head // empty' "$f" 2>/dev/null) || return 1
  [[ "$head" =~ ^[0-9a-f]{40}$ ]] || return 1
  printf '%s' "$head"
}

# feature_http_get <url> <body_out_file>: GET <url> and write the response
# body to <body_out_file>; print the HTTP status code. When a token is loaded
# it is passed to curl through a stdin config (`curl -K -`) as an
# `Authorization: Bearer` header, so the secret never appears in argv (and
# therefore not in `ps`). Uses the injectable curl command override.
feature_http_get() {
  local url=$1 body_out=$2
  local -a curl_arr=()
  split_cmd_array "$curl_cmd" curl_arr
  local token="" code=""
  token=$(load_serve_token) || token=""
  if [ -n "$token" ]; then
    if ! code=$(printf 'header = "Authorization: Bearer %s"\n' "$token" \
      | run_without_lock_fd "${curl_arr[@]}" -sS \
        --connect-timeout "$probe_timeout" --max-time "$probe_timeout" \
        -K - -o "$body_out" -w '%{http_code}' "$url" 2>/dev/null); then
      return 1
    fi
  else
    if ! code=$(run_without_lock_fd "${curl_arr[@]}" -sS \
        --connect-timeout "$probe_timeout" --max-time "$probe_timeout" \
        -o "$body_out" -w '%{http_code}' "$url" 2>/dev/null); then
      return 1
    fi
  fi
  printf '%s' "$code"
  return 0
}

# probe_truth_status <url>: the watchdog's lightweight tick check: the
# Feature Map truth endpoint must answer HTTP 200 (token-safe via
# feature_http_get). It never invokes bin/spawn.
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
  if [ "$code" != "200" ]; then
    LAST_PROBE_REASON="truth probe returned HTTP $code (expected 200) for /api/features/truth"
    return 1
  fi
  return 0
}

# probe_feature_contract <expected_head>: the fail-closed release contract for
# a control-plane upgrade/rollback. Both release-bound endpoints must agree
# with the head shipped by the active release and the truth purity report must
# be clean. Sets LAST_PROBE_REASON on the first mismatch; the caller's retry
# loop and automatic rollback handle the rest.
probe_feature_contract() {
  local expected_head=$1
  [[ "$expected_head" =~ ^[0-9a-f]{40}$ ]] || {
    LAST_PROBE_REASON="feature contract: expected head is not 40 lowercase hex"
    return 1
  }
  local base=${serve_url%/}
  local features_url="$base/api/features"
  local truth_url="$base/api/features/truth"
  local body_tmp code release_head head_field snap_head purity_clean
  body_tmp=$(mktemp "${TMPDIR:-/tmp}/spawn-feature-contract.XXXXXX")
  chmod 0600 "$body_tmp"

  if ! code=$(feature_http_get "$features_url" "$body_tmp"); then
    LAST_PROBE_REASON="feature contract: GET /api/features transport failed"
    rm -f -- "$body_tmp"
    return 1
  fi
  if [ "$code" != "200" ]; then
    LAST_PROBE_REASON="feature contract: GET /api/features returned HTTP $code (expected 200)"
    rm -f -- "$body_tmp"
    return 1
  fi
  release_head=$(jq -r '
    if ((.server_build_head | type) == "string" and (.server_build_head | length) > 0) then .server_build_head
    elif ((.main_landings.head | type) == "string" and (.main_landings.head | length) > 0) then .main_landings.head
    else empty end
  ' "$body_tmp" 2>/dev/null) || release_head=""
  head_field=$(jq -r '
    if ((.server_build_head | type) == "string" and (.server_build_head | length) > 0) then "server_build_head"
    elif ((.main_landings.head | type) == "string" and (.main_landings.head | length) > 0) then "main_landings.head"
    else "none" end
  ' "$body_tmp" 2>/dev/null) || head_field="none"
  if [ -z "$release_head" ]; then
    LAST_PROBE_REASON="feature contract: /api/features payload has no server_build_head or main_landings.head, or is not valid JSON"
    rm -f -- "$body_tmp"
    return 1
  fi
  if [ "$release_head" != "$expected_head" ]; then
    LAST_PROBE_REASON="feature contract: ${head_field}=${release_head:0:12} does not match release head ${expected_head:0:12}"
    rm -f -- "$body_tmp"
    return 1
  fi
  if ! jq -e '.live_anchor | type == "object"' "$body_tmp" >/dev/null 2>&1; then
    LAST_PROBE_REASON="feature contract: /api/features live_anchor is missing or not a JSON object"
    rm -f -- "$body_tmp"
    return 1
  fi
  if ! jq -e '
    (.missions | type == "array") and (
      .missions | all(
        .graph.single_truth_counts as $c |
        ($c | type == "object") and (
          ["undefined", "unproven", "verified", "live", "unverified_live_drift"] |
          all(. as $k | ($c[$k] | type == "number") and ($c[$k] >= 0) and (($c[$k] | floor) == $c[$k]))
        )
      )
    )
  ' "$body_tmp" >/dev/null 2>&1; then
    LAST_PROBE_REASON="feature contract: /api/features mission graph.single_truth_counts is missing or invalid"
    rm -f -- "$body_tmp"
    return 1
  fi

  : >"$body_tmp"
  if ! code=$(feature_http_get "$truth_url" "$body_tmp"); then
    LAST_PROBE_REASON="feature contract: GET /api/features/truth transport failed"
    rm -f -- "$body_tmp"
    return 1
  fi
  if [ "$code" != "200" ]; then
    LAST_PROBE_REASON="feature contract: GET /api/features/truth returned HTTP $code (expected 200)"
    rm -f -- "$body_tmp"
    return 1
  fi
  snap_head=$(jq -r '.snapshot_head // empty' "$body_tmp" 2>/dev/null) || snap_head=""
  purity_clean=$(jq -r '.purity.clean // empty' "$body_tmp" 2>/dev/null) || purity_clean=""
  if [ "$snap_head" != "$expected_head" ]; then
    LAST_PROBE_REASON="feature contract: truth snapshot_head=${snap_head:0:12} does not match release head ${expected_head:0:12}"
    rm -f -- "$body_tmp"
    return 1
  fi
  if [ "$purity_clean" != "true" ]; then
    LAST_PROBE_REASON="feature contract: truth purity.clean is not true (got '${purity_clean:-missing}')"
    rm -f -- "$body_tmp"
    return 1
  fi

  rm -f -- "$body_tmp"
  say "feature contract verified: /api/features ${head_field} and /api/features/truth snapshot_head are both ${expected_head:0:12}…; purity.clean=true"
  return 0
}

unit_list_has() {
  local needle=$1
  shift
  local u
  for u in "$@"; do
    [ "$u" = "$needle" ] && return 0
  done
  return 1
}

probe_role_health() {
  local target_role=$1 retries=$2 interval=$3
  shift 3
  local -a units=("$@")
  if [ "${#units[@]}" -eq 0 ]; then
    return 0
  fi
  local attempt ok unit check_serve=0 check_gw=0

  if role_has_control_plane "$target_role"; then
    if unit_list_has "spawn-serve.service" "${units[@]}"; then
      check_serve=1
    fi
    if unit_list_has "spawn-node-gateway.service" "${units[@]}"; then
      check_gw=1
    fi
  fi

  for ((attempt = 1; attempt <= retries; attempt++)); do
    ok=1
    LAST_PROBE_REASON=""
    for unit in "${units[@]}"; do
      if ! unit_is_healthy "$unit"; then
        ok=0
        break
      fi
    done
    if [ "$ok" -eq 1 ] && role_has_control_plane "$target_role"; then
      if [ "$check_serve" -eq 1 ] && ! http_probe "serve" "$serve_url" "$serve_expect_codes"; then
        ok=0
      elif [ "$check_gw" -eq 1 ] && ! http_probe "node-gateway" "$gateway_url" "$gateway_expect_codes"; then
        ok=0
      fi
      # Watchdog-only optional truth tick (HTTP 200); empty in a self-upgrade run.
      if [ "$ok" -eq 1 ] && [ -n "${watchdog_truth_url:-}" ] &&
         ! probe_truth_status "$watchdog_truth_url"; then
        ok=0
      fi
      # Opt-in fail-closed Feature Map contract against the active release head.
      if [ "$ok" -eq 1 ] && feature_contract_enabled; then
        local contract_tag contract_head
        contract_tag=$(link_release_tag "$rsi_dir/current")
        [ -n "$contract_tag" ] || contract_tag=$version
        contract_head=$(read_feature_landings_head "$contract_tag")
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
        LAST_PROBE_REASON="custom SPAWN_UPGRADE_HEALTH_CMD failed"
        ok=0
      fi
    fi
    if [ "$ok" -eq 1 ]; then
      return 0
    fi
    if [ "$attempt" -lt "$retries" ] && [ "$interval" -gt 0 ]; then
      sleep "$interval"
    fi
  done
  return 1
}

verify_worker_settle() {
  local settle_secs=$1
  shift
  local -a units=("$@")
  [ "$settle_secs" -gt 0 ] || return 0
  [ "${#units[@]}" -gt 0 ] || return 0

  say "verifying worker stability window (${settle_secs}s)"
  local tick unit
  for ((tick = 1; tick <= settle_secs; tick++)); do
    sleep 1
    for unit in "${units[@]}"; do
      if ! unit_is_healthy "$unit"; then
        LAST_PROBE_REASON="worker stability window failed at ${tick}/${settle_secs}s: $LAST_PROBE_REASON"
        return 1
      fi
    done
    if [ -n "${SPAWN_UPGRADE_HEALTH_CMD:-}" ]; then
      if ! run_without_lock_fd bash -c "$SPAWN_UPGRADE_HEALTH_CMD"; then
        LAST_PROBE_REASON="worker stability window failed at ${tick}/${settle_secs}s: custom SPAWN_UPGRADE_HEALTH_CMD failed"
        return 1
      fi
    fi
  done
  return 0
}

release_has_verified_feature_snapshots() {
  local release_dir=$1
  local sums_file="$release_dir/SHA256SUMS"
  [ -f "$sums_file" ] && [ ! -L "$sums_file" ] || return 1

  local has_cov=0 has_reg=0 line rel
  while IFS= read -r line || [ -n "$line" ]; do
    [[ "$line" != *$'\r' ]] || return 1
    [[ "$line" =~ ^[[:space:]]*$ ]] && continue
    [[ "$line" =~ ^[[:space:]]*# ]] && continue
    [[ "$line" =~ ^([0-9a-fA-F]{64})\ ([ \*])(.+)$ ]] || continue
    rel=${BASH_REMATCH[3]}
    while [[ "$rel" == ./* ]]; do
      rel=${rel#./}
    done
    case "$rel" in
      feature-coverage.json) has_cov=1 ;;
      registry.json) has_reg=1 ;;
    esac
  done <"$sums_file"

  [ "$has_cov" -eq 1 ] && [ "$has_reg" -eq 1 ] || return 1
  [ -f "$release_dir/feature-coverage.json" ] && [ ! -L "$release_dir/feature-coverage.json" ] && [ -s "$release_dir/feature-coverage.json" ] || return 1
  [ -f "$release_dir/registry.json" ] && [ ! -L "$release_dir/registry.json" ] && [ -s "$release_dir/registry.json" ] || return 1
  return 0
}

sync_control_plane_feature_snapshot_dropins() {
  local tag=$1 target_role=$2 active_unit_count=${3:-0}
  role_has_control_plane "$target_role" || return 0

  local release_dir="$rsi_dir/releases/$tag"
  local rsi_clean=${rsi_dir%/}
  [ -n "$rsi_clean" ] || rsi_clean="/"
  local dropin_rsi_dir
  if [ -n "${HOME-}" ] && [ "$rsi_clean" = "${HOME%/}/.local/share/spawn-rsi" ]; then
    dropin_rsi_dir='%h/.local/share/spawn-rsi'
  else
    dropin_rsi_dir=$rsi_clean
  fi
  case "$dropin_rsi_dir" in
    *$'\n'* | *$'\r'*)
      LAST_PROBE_REASON="invalid newline/CR in rsi_dir for control-plane snapshot drop-in"
      return 1
      ;;
  esac

  local want_dropin=0
  if release_has_verified_feature_snapshots "$release_dir"; then
    want_dropin=1
  fi

  local changed=0 unit dropin_dir dropin_file tmp
  for unit in spawn-serve.service spawn-core.service; do
    dropin_dir="$unit_dir/${unit}.d"
    dropin_file="$dropin_dir/50-feature-coverage-snapshot.conf"
    if [ "$want_dropin" -eq 1 ]; then
      if ! mkdir -p "$dropin_dir"; then
        LAST_PROBE_REASON="failed to create drop-in dir $dropin_dir"
        return 1
      fi
      tmp="$dropin_dir/.50-feature-coverage-snapshot.conf.tmp.$$"
      if ! {
        printf '# Managed by deploy/self-upgrade.sh (--role %s).\n' "$target_role"
        printf '# Enabled only when verified current/feature-coverage.json and current/registry.json exist.\n'
        printf '[Service]\n'
        printf 'Environment=SPAWN_FEATURE_COVERAGE_SNAPSHOT=%s/current/feature-coverage.json\n' "$dropin_rsi_dir"
        printf 'Environment=SPAWN_FEATURE_REGISTRY=%s/current/registry.json\n' "$dropin_rsi_dir"
      } >"$tmp"; then
        rm -f -- "$tmp"
        LAST_PROBE_REASON="failed to write temp drop-in $tmp"
        return 1
      fi
      if [ ! -f "$dropin_file" ] || [ -L "$dropin_file" ] || ! cmp -s "$tmp" "$dropin_file"; then
        if ! { chmod 0644 "$tmp" && mv -f -- "$tmp" "$dropin_file"; }; then
          rm -f -- "$tmp"
          LAST_PROBE_REASON="failed to install drop-in $dropin_file"
          return 1
        fi
        changed=1
      else
        rm -f -- "$tmp"
      fi
    else
      if [ -e "$dropin_file" ] || [ -L "$dropin_file" ]; then
        if ! rm -f -- "$dropin_file"; then
          LAST_PROBE_REASON="failed to remove stale drop-in $dropin_file"
          return 1
        fi
        rmdir -- "$dropin_dir" 2>/dev/null || true
        changed=1
      fi
    fi
  done

  if [ "$changed" -eq 1 ]; then
    local -a sysctl_arr=()
    split_cmd_array "$systemctl_cmd" sysctl_arr
    if [ "$active_unit_count" -gt 0 ]; then
      if ! run_without_lock_fd "${sysctl_arr[@]}" daemon-reload; then
        LAST_PROBE_REASON="systemctl daemon-reload failed"
        return 1
      fi
    else
      run_without_lock_fd "${sysctl_arr[@]}" daemon-reload >/dev/null 2>&1 || true
    fi
  fi
  return 0
}

perform_rollback() {
  local actor=$1 from_tag=$2 prev_tag=$3 target_role=$4 reason_raw=$5
  shift 5
  local -a units=("$@")
  local started_ep started_iso
  started_ep=$(now_epoch)
  started_iso=$(iso_from_epoch "$started_ep")

  if [ -z "$prev_tag" ] || ! validate_release_tag "$prev_tag" || [ ! -d "$rsi_dir/releases/$prev_tag" ]; then
    write_upgrade_state "rollback_failed" "$target_role" "$from_tag" "$prev_tag" \
      "$started_iso" "$started_ep" 0 0 "$from_tag" "rollback unavailable: missing release '$prev_tag' ($reason_raw)"
    append_upgrade_audit "$actor" "rollback_failed" "$target_role" "$from_tag" "$prev_tag" "$reason_raw"
    return 1
  fi

  warn "rolling back ($actor): $from_tag -> $prev_tag ($reason_raw)"
  if [ -f "$rsi_dir/releases/$prev_tag/web.tar.gz" ] && [ ! -d "$rsi_dir/web-extracted/$prev_tag" ]; then
    if ! (validate_web_tarball "$rsi_dir/releases/$prev_tag/web.tar.gz" && prepare_web_assets "$prev_tag"); then
      write_upgrade_state "rollback_failed" "$target_role" "$from_tag" "$prev_tag" \
        "$started_iso" "$started_ep" 0 0 "$from_tag" "rollback web restore failed: $reason_raw"
      append_upgrade_audit "$actor" "rollback_failed" "$target_role" "$from_tag" "$prev_tag" "$reason_raw"
      return 1
    fi
  fi
  if ! activate_release_links "$prev_tag" 0; then
    write_upgrade_state "rollback_failed" "$target_role" "$from_tag" "$prev_tag" \
      "$started_iso" "$started_ep" 0 0 "$from_tag" "rollback link restore failed: $reason_raw"
    append_upgrade_audit "$actor" "rollback_failed" "$target_role" "$from_tag" "$prev_tag" "$reason_raw"
    return 1
  fi
  # Pin previous symlink to the rolled-back target so repeat runs remain idempotent/debounced.
  atomic_symlink "releases/$prev_tag" "$rsi_dir/previous"

  # Never start units that the owner cleanly stopped prior to or during the rollback window.
  settle_rollback_stopped_units "$target_role" || warn "could not update $(rollback_stopped_file)"
  local -a rollback_units=(${units[@]+"${units[@]}"})
  filter_out_cleanly_stopped_units "$target_role" rollback_units

  # Each unit comes back in turn, its socket unit (and watcher) holding its
  # listener stopped with it first (a cleanly stopped unit's are left as
  # they are).
  if ! sync_control_plane_feature_snapshot_dropins "$prev_tag" "$target_role" "${#rollback_units[@]}" || ! rollback_stop_and_restart_units "$prev_tag" "$target_role" ${rollback_units[@]+"${rollback_units[@]}"} || ! probe_role_health "$target_role" "$probe_retries" "$probe_interval" ${rollback_units[@]+"${rollback_units[@]}"}; then
    local full_reason="$reason_raw; rollback recovery failed: ${LAST_PROBE_REASON:-restart error}"
    warn "rollback recovery failed ($actor): $full_reason"
    write_upgrade_state "rollback_failed" "$target_role" "$prev_tag" "$prev_tag" \
      "$started_iso" "$started_ep" 0 0 "$from_tag" "$full_reason"
    append_upgrade_audit "$actor" "rollback_failed" "$target_role" "$from_tag" "$prev_tag" "$full_reason"
    return 1
  fi

  # Only the units this rollback restarted and verified healthy leave the
  # record; one a --units rollback left out stays.
  unmark_rollback_stopped_units "$target_role" ${rollback_units[@]+"${rollback_units[@]}"} || warn "could not update $(rollback_stopped_file)"
  write_upgrade_state "rolled_back" "$target_role" "$prev_tag" "$prev_tag" \
    "$started_iso" "$started_ep" 0 0 "$from_tag" "$reason_raw"
  append_upgrade_audit "$actor" "rolled_back" "$target_role" "$from_tag" "$prev_tag" "$reason_raw"
  say "rolled back cleanly to $prev_tag"
  # Symmetric deploy anchor: the restored prev_tag is now the live control
  # plane, so record ITS feature-landings head as deploy.finished with a
  # rollback reason. Best-effort and non-fatal, exactly like the forward path;
  # the rollback itself has already succeeded and is audited above.
  if role_has_control_plane "$target_role"; then
    record_control_plane_deploy_finished "$prev_tag" "rollback $from_tag -> $prev_tag" || true
  fi
  return 0
}

run_pre_backup() {
  [ "$skip_backup" -eq 0 ] || return 0
  if [ -n "$pre_backup_cmd" ]; then
    say "running pre-upgrade backup hook"
    run_without_lock_fd_redacted all bash -c "$pre_backup_cmd" || die_refuse "pre-upgrade backup command failed"
  elif [ -n "$backup_unit" ]; then
    local -a sysctl_arr=()
    split_cmd_array "$systemctl_cmd" sysctl_arr
    say "starting pre-upgrade backup unit $backup_unit"
    run_without_lock_fd_redacted all "${sysctl_arr[@]}" start "$backup_unit" ||
      die_refuse "pre-upgrade backup unit $backup_unit failed"
  fi
}

drain_worker_before_switch() {
  [ "$skip_drain" -eq 0 ] || return 0
  local -a sysctl_arr=()
  split_cmd_array "$systemctl_cmd" sysctl_arr
  local should_drain=0
  if [ "${SPAWN_UPGRADE_DRAIN_ALWAYS:-0}" = "1" ] || "${sysctl_arr[@]}" is-active --quiet spawn-integrate.service; then
    should_drain=1
  fi
  [ "$should_drain" -eq 1 ] || return 0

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

  # Stop spawn-integrate cleanly right after drain (before switching symlinks)
  # for any worker-bearing role (worker-node or unified) so Restart=always does
  # not immediately respawn it on the old binary with NRestarts>0 before
  # restart_units runs; record it as stopped so any post-drain failure rolls
  # back and brings it back cleanly.
  if role_has_worker "$role" && unit_list_has "spawn-integrate.service" ${STATE_UNITS[@]+"${STATE_UNITS[@]}"}; then
    local integrate_unit="spawn-integrate.service"
    local prev_line ran_before after
    prev_line=$(rollback_stopped_state "$role" "$integrate_unit") || prev_line=""
    ran_before=$(unit_run_state "$integrate_unit")
    if ! set_rollback_stopped_state "$role" "$integrate_unit" stopping; then
      die_refuse "cannot record $integrate_unit in $(rollback_stopped_file)"
    fi
    if ! run_without_lock_fd "${sysctl_arr[@]}" stop "$integrate_unit"; then
      after=unknown
      [ "$ran_before" = down ] || after=$(unit_run_state "$integrate_unit")
      if [ "$ran_before" = down ] || [ "$after" = runs ]; then
        restore_rollback_stopped_state "$role" "$integrate_unit" "$prev_line" || warn "cannot update $(rollback_stopped_file)"
      elif [ "$ran_before" = runs ] && [ "$after" = down ]; then
        set_rollback_stopped_state "$role" "$integrate_unit" stopped || warn "cannot update $(rollback_stopped_file)"
      fi
      die_refuse "systemctl stop $integrate_unit failed after drain"
    fi
    if ! set_rollback_stopped_state "$role" "$integrate_unit" stopped; then
      die_refuse "cannot record $integrate_unit in $(rollback_stopped_file)"
    fi
  fi
}

run_init_db() {
  role_has_control_plane "$role" || return 0
  [ "$skip_init_db" != "1" ] || return 0
  say "running schema migration check (spawn init-db)"
  if [ -n "${SPAWN_UPGRADE_INIT_DB_CMD:-}" ]; then
    run_without_lock_fd_redacted all bash -c "$SPAWN_UPGRADE_INIT_DB_CMD" || {
      LAST_PROBE_REASON="SPAWN_UPGRADE_INIT_DB_CMD failed"
      return 1
    }
  else
    run_without_lock_fd_redacted stderr-only "$rsi_dir/bin/spawn" init-db || {
      LAST_PROBE_REASON="spawn init-db failed"
      return 1
    }
  fi
}

# After a clean control-plane transition, record the target release's shipped
# commit as one successful `deploy.finished` event so the feature map's
# file-landed capabilities (the release-built feature-landings.json cards) can
# reach `live` once the upgraded/rolled-back control plane is healthy.
#
#   record_control_plane_deploy_finished <target_tag> <reason>
#
# Both the forward upgrade (`<version>` with reason `self-upgrade <tag>`) and
# `perform_rollback` (restoring `prev_tag` with reason
# `rollback <from_tag> -> <prev_tag>`) call this with the tag that is now live,
# so the deploy anchor is symmetric and always names the active release's head.
# The head is read from `<rsi_dir>/releases/<target_tag>/feature-landings.json`
# (`.head`, validated as exactly 40 lowercase hex) and the release binary used
# is `<rsi_dir>/releases/<target_tag>/spawn`. This is best-effort bookkeeping:
# a missing/invalid landings file or symlink, an unset SPAWN_DATABASE_URL or a
# failed `spawn mission deployed` is a clear non-fatal warning. The DSN and any
# command output pass through the secret redactor and are never printed raw.
record_control_plane_deploy_finished() {
  role_has_control_plane "$role" || return 0
  local target_tag=${1:-$version}
  local reason=${2:-"self-upgrade $target_tag"}
  validate_release_tag "$target_tag" || {
    warn "deploy record: invalid target tag '$target_tag'; not recording deploy.finished"
    return 0
  }
  local release_dir="$rsi_dir/releases/$target_tag"
  local landings_file="$release_dir/feature-landings.json"
  if [ ! -d "$release_dir" ] || [ -L "$release_dir" ]; then
    warn "deploy record: release directory missing or symlink: $release_dir; not recording deploy.finished"
    return 0
  fi
  if [ ! -f "$landings_file" ] || [ -L "$landings_file" ] || [ ! -s "$landings_file" ]; then
    warn "deploy record: $landings_file is missing, empty or a symlink; not recording deploy.finished for $target_tag (file-landed capabilities stay implemented until a deploy is recorded)"
    return 0
  fi
  local head_sha
  head_sha=$(jq -r '.head // empty' "$landings_file" 2>/dev/null) || head_sha=""
  if [[ ! "$head_sha" =~ ^[0-9a-f]{40}$ ]]; then
    warn "deploy record: feature-landings.json .head is not a 40-character lowercase hex commit (got '${head_sha:0:12}'); not recording deploy.finished for $target_tag"
    return 0
  fi
  if [ -z "${SPAWN_DATABASE_URL:-}" ]; then
    warn "deploy record: SPAWN_DATABASE_URL is unset in the upgrade environment; not recording deploy.finished for $target_tag at ${head_sha:0:12}… (the feature map keeps file-landed capabilities at implemented with an unverified gap until a deploy is recorded)"
    return 0
  fi
  local spawn_bin="$release_dir/spawn"
  if [ ! -x "$spawn_bin" ] || [ -L "$spawn_bin" ]; then
    warn "deploy record: release spawn binary is missing, not executable or a symlink: $spawn_bin; not recording deploy.finished"
    return 0
  fi
  local rec_out="" rec_rc=0
  rec_out=$( "$spawn_bin" mission deployed --head "$head_sha" --ok true --by owner --reason "$reason" 2>&1 ) || rec_rc=$?
  if [ "$rec_rc" -ne 0 ]; then
    warn "deploy record: 'spawn mission deployed' failed (rc=$rec_rc) for $target_tag; deploy.finished was NOT recorded: $(sanitize_text "$rec_out")"
    return 0
  fi
  say "recorded deploy.finished ok=true by=owner head=${head_sha:0:12}… reason=\"$reason\""
  return 0
}

# The tree the missions run from (`$rsi_dir/controllers/spawn`, the live
# generation deploy/controller.sh builds) comes from the missions' own
# source (`$rsi_dir/missions/spawn.git` main), not from this release: a
# worker or unified upgrade of the binaries leaves it on the commit it was
# built at, and the missions keep running that tree's gate and scenarios.
# When it lags main, build and activate a generation of main with the same
# web/node_modules and gate slots the live generation carries. Best-effort:
# the upgrade already succeeded, so a failure is a warning.
sync_controller_checkout() {
  local controller="$rsi_dir/controllers/spawn"
  local missions="$rsi_dir/missions/spawn.git"
  [ -d "$controller" ] && [ -f "$controller/.controller" ] || return 0
  [ -d "$missions" ] || return 0
  local current="" main
  current=$(cat "$controller/.controller" 2>/dev/null) || current=""
  [[ $current =~ ^[0-9a-f]{40}$ ]] || return 0
  main=$(git --git-dir="$missions" rev-parse --verify --quiet main) || return 0
  [ "$current" != "$main" ] || return 0
  # Only a commit the missions' source holds may be built: a controller on
  # a commit it does not hold is left for a person to look at.
  if ! git --git-dir="$missions" cat-file -e "$current^{commit}" 2>/dev/null; then
    warn "controller sync: $controller is on $current, which $missions does not hold; left alone"
    return 0
  fi
  local script="$controller/deploy/controller.sh"
  [ -f "$script" ] || return 0
  local modules="$controller/web/node_modules" gate="$controller/bin/spawn-gate"
  [ -d "$modules" ] || modules=""
  { [ -x "$gate" ] && [ ! -L "$gate" ]; } || gate=""
  local -a slots=()
  local arch path
  for arch in x86_64 aarch64; do
    path="$controller/bin/spawn-gate-linux-$arch"
    if [ -x "$path" ] && [ ! -L "$path" ]; then
      slots+=("--gate-linux-$arch" "$path")
    fi
  done
  if SPAWN_BIN="$rsi_dir/bin/spawn" bash "$script" update spawn "$missions" "$main" \
    "$modules" "$gate" ${slots[@]+"${slots[@]}"} >/dev/null 2>&1; then
    say "controller sync: controllers/spawn ${current:0:12} -> ${main:0:12}"
  else
    warn "controller sync: controller.sh update spawn failed; controllers/spawn stays on ${current:0:12} (update it by hand)"
  fi
  return 0
}

parse_self_upgrade_args() {
  local need_val
  need_val() {
    [ "$#" -ge 2 ] && [ -n "$2" ] || die_usage "$1 requires a non-empty value"
  }
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --rsi-dir) need_val "$@"; rsi_dir=$2; shift ;;
      --unit-dir) need_val "$@"; unit_dir=$2; shift ;;
      --role) need_val "$@"; role=$2; shift ;;
      --version) need_val "$@"; version=$2; shift ;;
      --rollback) rollback=1 ;;
      --update-id) need_val "$@"; update_id=$2; shift ;;
      --systemd-run) need_val "$@"; systemd_run_cmd=$2; shift ;;
      --reason) [ "$#" -ge 2 ] || die_usage "--reason requires a value"; reason=$2; shift ;;
      --dry-run) dry_run=1 ;;
      --units) need_val "$@"; units_csv=$2; units_set=1; shift ;;
      --db-blind) db_blind=1 ;;
      --allow-no-active-units) allow_no_active_units=1 ;;
      --serve-url) need_val "$@"; serve_url=$2; shift ;;
      --serve-expect-codes) need_val "$@"; serve_expect_codes=$2; shift ;;
      --gateway-url) need_val "$@"; gateway_url=$2; shift ;;
      --gateway-expect-codes) need_val "$@"; gateway_expect_codes=$2; shift ;;
      --verify-feature-contract) verify_feature_contract=1 ;;
      --serve-token-file) need_val "$@"; serve_token_file=$2; shift ;;
      --pre-backup-cmd) need_val "$@"; pre_backup_cmd=$2; shift ;;
      --backup-unit) need_val "$@"; backup_unit=$2; shift ;;
      --skip-backup) skip_backup=1 ;;
      --skip-init-db) skip_init_db=1 ;;
      --skip-drain) skip_drain=1 ;;
      --drain-timeout) need_val "$@"; drain_timeout=$2; shift ;;
      --probe-retries) need_val "$@"; probe_retries=$2; shift ;;
      --probe-interval) need_val "$@"; probe_interval=$2; shift ;;
      --probe-timeout) need_val "$@"; probe_timeout=$2; shift ;;
      --worker-settle-secs) need_val "$@"; worker_settle_secs=$2; shift ;;
      --watch-window-secs) need_val "$@"; watch_window_secs=$2; shift ;;
      --systemctl) need_val "$@"; systemctl_cmd=$2; shift ;;
      --curl) need_val "$@"; curl_cmd=$2; shift ;;
      -h | --help) usage ;;
      *) die_usage "unknown argument: $1" ;;
    esac
    shift
  done

  case "$role" in
    control-plane | worker-node | unified) ;;
    *) die_usage "--role must be 'control-plane', 'worker-node', or 'unified'" ;;
  esac
  if [ "$rollback" -eq 1 ] && [ -n "$version" ]; then
    die_usage "cannot combine --rollback with --version"
  fi
  if [ "$rollback" -eq 0 ] && [ -z "$version" ]; then
    die_usage "give either --version <tag> or --rollback"
  fi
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
  local out_var=$1 state_file="$rsi_dir/upgrade-state.json"
  [ -f "$state_file" ] || return 1
  local -a loaded=()
  local u
  while IFS= read -r u; do
    [ -n "$u" ] || continue
    u=$(canonical_unit_name "$u")
    unit_list_has "$u" ${loaded[@]+"${loaded[@]}"} || loaded+=("$u")
  done < <(jq -r '(.units // [])[]' "$state_file" 2>/dev/null || true)
  [ "${#loaded[@]}" -gt 0 ] || return 1
  eval "$out_var=(\"\${loaded[@]}\")"
  return 0
}

main() {
  init_upgrade_defaults
  trap cleanup_self_upgrade_tmp EXIT
  local -a orig_args=("$@")
  parse_self_upgrade_args "$@"

  local tool
  for tool in jq sha256sum; do
    command -v "$tool" >/dev/null 2>&1 || die_refuse "required tool not found in PATH: $tool"
  done

  [ -d "$rsi_dir" ] || die_refuse "rsi directory not found: $rsi_dir"
  if [ "$dry_run" -eq 0 ]; then
    [ -n "$update_id" ] || update_id=$(new_update_id)
    # Before the lock, which the transient unit's run takes.
    local -a hosts=()
    resolve_units_for_role "$role" hosts installed
    handoff_if_self_hosted ${hosts[@]+"${hosts[@]}"} -- "${orig_args[@]}"
  fi
  eval "exec ${LOCK_FD}>>\"\$rsi_dir/self-upgrade.lock\""
  flock -n "$LOCK_FD" || die_refuse "another upgrade or watchdog holds $rsi_dir/self-upgrade.lock"

  local -a units=()
  # A unit restarted since a rollback stopped it, stopped cleanly since, is
  # its owner's stop; a stop recorded but never taken effect is no stop.
  [ "$dry_run" -eq 1 ] || settle_rollback_stopped_units "$role" || warn "could not update $(rollback_stopped_file)"
  if [ "$rollback" -eq 1 ]; then
    if [ "$units_set" -eq 1 ]; then
      resolve_units_for_role "$role" units installed
    elif ! read_state_units_if_available units; then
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
    local rb_reason=${reason:-"manual --rollback"}
    if perform_rollback "self-upgrade" "${cur_tag:-none}" "$prev_tag" "$role" "$rb_reason" ${units[@]+"${units[@]}"}; then
      exit 0
    else
      exit 4
    fi
  fi

  verify_release "$version" "$role"

  if [ "$dry_run" -eq 1 ]; then
    say "dry-run ok: verified release $version for role $role (units: ${units[*]:-none})"
    exit 0
  fi

  prepare_web_assets "$version"
  run_pre_backup
  if role_has_worker "$role"; then
    drain_worker_before_switch
  fi
  bootstrap_legacy_live_release cur_tag

  local started_ep started_iso prev_for_state watch_until
  started_ep=$(now_epoch)
  started_iso=$(iso_from_epoch "$started_ep")
  if [ -n "$cur_tag" ] && [ "$cur_tag" != "$version" ] && [ -d "$rsi_dir/releases/$cur_tag" ]; then
    prev_for_state=$cur_tag
  else
    prev_for_state=$prev_tag
  fi

  say "impact: update_id=$update_id role=$role ${cur_tag:-none} -> $version restarts ${#units[@]} unit(s): ${units[*]:-none}; HTTP/UI pause briefly while they restart, spawn-hc sessions survive and drained work resumes after the restart; a failed probe rolls back to ${prev_for_state:-none}"
  write_upgrade_state "upgrading" "$role" "$version" "$prev_for_state" \
    "$started_iso" "$started_ep" 0 0 "" "activating $version"
  append_upgrade_audit "self-upgrade" "upgrading" "$role" "${cur_tag:-none}" "$version" "activating $version"

  activate_release_links "$version" 1
  write_upgrade_state "trial_prepared" "$role" "$version" "$prev_for_state" \
    "$started_iso" "$started_ep" 0 0 "" "trial of $version prepared"
  append_upgrade_audit "self-upgrade" "trial_prepared" "$role" "${cur_tag:-none}" "$version" "trial of $version prepared"

  local fail_reason=""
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
    if perform_rollback "self-upgrade" "$version" "$prev_for_state" "$role" "$fail_reason" ${units[@]+"${units[@]}"}; then
      exit 3
    else
      exit 4
    fi
  fi

  local finish_ep active_reason state_reason
  finish_ep=$(now_epoch)
  watch_until=$((finish_ep + watch_window_secs))
  active_reason="verified healthy"
  state_reason=""
  if [ "${#units[@]}" -eq 0 ]; then
    active_reason="staged (0 active units; no units restarted or verified)"
    state_reason=$active_reason
  fi
  # Only the units this upgrade restarted and verified healthy leave the
  # record; one a --units upgrade left out stays.
  unmark_rollback_stopped_units "$role" ${units[@]+"${units[@]}"} || warn "could not update $(rollback_stopped_file)"
  write_upgrade_state "active" "$role" "$version" "$prev_for_state" \
    "$started_iso" "$started_ep" "$watch_until" 0 "" "$state_reason"
  append_upgrade_audit "self-upgrade" "active" "$role" "${cur_tag:-none}" "$version" "$active_reason"
  if [ "${#units[@]}" -eq 0 ]; then
    say "upgrade staged (0 active units; no units verified): role=$role current=$version previous=${prev_for_state:-none} watch_until=$watch_until"
  else
    say "upgrade active: role=$role current=$version previous=${prev_for_state:-none} watch_until=$watch_until"
  fi
  # Control-plane only: record the release head as a successful deploy so the
  # feature map's file-landed capabilities can honestly reach live. This runs
  # only AFTER probe_role_health (including the optional feature contract) has
  # passed and the active state/audit are written, so a failed gate that
  # triggers the automatic rollback never records the new tag; the rollback
  # records prev_tag symmetrically. Never fatal: the upgrade already succeeded
  # and is audited above.
  record_control_plane_deploy_finished "$version" "self-upgrade $version"
  prune_old_releases "$version" "$prev_for_state" || warn "post-upgrade release prune failed"
  # A worker or unified host also runs the missions: bring their controller
  # tree to main when this upgrade left it behind (never fatal).
  if [ "$role" = "worker-node" ] || [ "$role" = "unified" ]; then
    sync_controller_checkout
  fi
  exit 0
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  main "$@"
fi
