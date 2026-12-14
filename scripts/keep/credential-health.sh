#!/bin/bash
# credential-health: level-triggered health check over credentials.manifest, plus
# read-only --audit-keep-migration [--json] and --validate-manifest <path>.
# Reads only names, modes, sizes, times, unit directives, health URLs, status lines,
# and SHA-256 digests (via sha256sum); never prints or records secret bytes.
# Exits 0 on normal check or clean audit, 1 on audit violations, 2 on invalid args/manifest.
set -u
kind=credential_health
here=$(cd "$(dirname "$0")" && pwd)
controller=$(cd "$here/../.." && pwd)
manifest=${CH_MANIFEST:-$here/credentials.manifest}
keep_dir=${CH_KEEP_DIR:-/run/keep}
unit_dir=${CH_UNIT_DIR:-$HOME/.config/systemd/user}
cred_root=${CH_CREDENTIALS_ROOT:-${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/credentials}
grace=${CH_BOOT_GRACE_S:-900}
deploy_units=${CH_DEPLOY_SYSTEMD_DIR-}
host_subject=spawn-units
cred_classes="delivery_missing not_loaded service_down auth_failure call_failure legacy_env scanner_source"
dead_proxy_literal=127.0.0.1:10801
row_sep=$'\x1f'

say() { printf 'credential-health: %s\n' "$*"; }
refuse() { say "$* (in $manifest): nothing checked"; exit 2; }
usage_error() {
  say "$* (usage: credential-health.sh [--audit-keep-migration [--json] | --validate-manifest <path>])"
  exit 2
}

mode=check
audit_json=0
while [ "$#" -gt 0 ]; do
  case $1 in
    --audit-keep-migration) [ "$mode" = check ] || usage_error "conflicting flags: $1"; mode=audit ;;
    --json) [ "$mode" = audit ] || usage_error "--json requires --audit-keep-migration"; audit_json=1 ;;
    --validate-manifest)
      [ "$mode" = check ] || usage_error "conflicting flags: $1"
      [ "$#" -ge 2 ] || usage_error "--validate-manifest requires <path>"
      shift; manifest=$1; mode=validate ;;
    *) usage_error "unknown argument: $1" ;;
  esac
  shift
done

uptime_s() { if [ -n "${CH_UPTIME_S-}" ]; then echo "$CH_UPTIME_S"; else cut -d. -f1 /proc/uptime; fi; }
home_path() { case $1 in "~/"*) printf '%s\n' "$HOME/${1#"~/"}" ;; *) printf '%s\n' "$1" ;; esac; }
trim() { local s=$1; s=${s#"${s%%[![:space:]]*}"}; printf '%s' "${s%"${s##*[![:space:]]}"}"; }
unquote_rhs() { local r; r=$(trim "${1#*=}"); r=${r#\"}; r=${r%\"}; trim "$r"; }
sha256_hex() { sha256sum -- "$1" 2>/dev/null | awk '{ print $1 }'; }

loaded_credential_path() {
  local p="$cred_root/$1/$2"
  if [ ! -L "$p" ] && [ -f "$p" ] && [ -r "$p" ]; then printf '%s\n' "$p"; fi
}

expand_socket_path() {
  local s=$1 rt=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
  case $s in
    "~/"*) printf '%s\n' "$HOME/${s#"~/"}" ;;
    "%t/"*) printf '%s\n' "$rt/${s#"%t/"}" ;;
    *) printf '%s\n' "$s" ;;
  esac
}

valid_health_url() {
  [[ $1 == - || $1 =~ ^https?://[^[:space:]]+$ || $1 =~ ^unix://(/|~/|%t/)[^[:space:]|]+\|/[^[:space:]|]*$ ]]
}

probe_health_url() {
  local u=$1 rest sock http_path code=""
  case $u in
    unix://*)
      rest=${u#unix://}; sock=${rest%%|*}; http_path=${rest#*|}
      if [ "$sock" = "$rest" ] || [ -z "$sock" ] || [[ $http_path != /* ]]; then printf '000'; return 0; fi
      sock=$(expand_socket_path "$sock")
      if [ -L "$sock" ] || [ ! -S "$sock" ]; then printf '000'; return 0; fi
      code=$(curl -s -m 5 --connect-timeout 5 --unix-socket "$sock" -o /dev/null -w '%{http_code}' -- "http://localhost${http_path}" 2>/dev/null) || true
      ;;
    *)
      code=$(curl -s -m 5 --connect-timeout 5 -o /dev/null -w '%{http_code}' -- "$u" 2>/dev/null) || true
      ;;
  esac
  if [[ $code =~ ^[0-9]{3}$ ]]; then printf '%s' "$code"; else printf '000'; fi
}

health_url_label() {
  local u=$1 rest
  case $u in
    unix://*\|*) printf '%s' "${u#*|}" ;;
    http://* | https://*)
      rest=${u#*://}
      if [[ $rest == */* ]]; then printf '/%s' "${rest#*/}"; else printf '/'; fi ;;
    *) printf '%s' "/healthz" ;;
  esac
}

unit_has_legacy_env_file() { # <unit_text> <legacy_expanded> <legacy_raw>
  local text=$1 leg=$2 leg_raw=${3-} base=${2##*/} leg_raw_exp line rhs
  leg_raw_exp=$(home_path "$leg_raw")
  while IFS= read -r line; do
    line=$(trim "$line")
    [[ $line =~ ^EnvironmentFile[[:space:]]*= ]] || continue
    rhs=$(unquote_rhs "$line")
    rhs=${rhs#-}
    case $rhs in
      "%h/"*) rhs="$HOME/${rhs#"%h/"}" ;;
      "~/"*)  rhs="$HOME/${rhs#"~/"}" ;;
    esac
    if [ "$rhs" = "$leg" ] || [ "$rhs" = "$leg_raw" ] || [ "$rhs" = "$leg_raw_exp" ] ||
       { [ -n "$base" ] && [ "${rhs##*/}" = "$base" ]; }; then
      return 0
    fi
  done <<<"$text"
  return 1
}

rows=()
load_and_validate_manifest() {
  local line combined i r
  local -a f
  rows=()
  [ -f "$manifest" ] && [ -r "$manifest" ] || refuse "no readable manifest file"
  while IFS= read -r line || [ -n "$line" ]; do
    case $(trim "$line") in "" | "#"*) continue ;; esac
    [[ $line != *"#"* ]] || refuse "a '#' inside a row (a comment goes on a line of its own)"
    IFS='|' read -r -a f <<<"$line"
    if [ "${#f[@]}" = 8 ] && [[ $(trim "${f[2]}") == unix://* ]] && [[ $(trim "${f[3]}") == /* ]]; then
      combined="$(trim "${f[2]}")|$(trim "${f[3]}")"
      f=("${f[0]}" "${f[1]}" "$combined" "${f[4]}" "${f[5]}" "${f[6]}" "${f[7]}")
    fi
    [ "${#f[@]}" = 7 ] || refuse "a row without 7 fields"
    for i in 0 1 2 3 4 5 6; do f[i]=$(trim "${f[i]}"); [ -n "${f[i]}" ] || refuse "a row with an empty field"; done
    [[ ${f[0]} =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || refuse "an id that is not a file name"
    [ "${f[0]}" != "$host_subject" ] || refuse "the id $host_subject (the unit_drift alert's subject)"
    valid_health_url "${f[2]}" || refuse "a health URL that is not http(s):// or unix://<socket>|<path>"
    [[ ${f[4]} != */ && ${f[6]} != */ ]] || refuse "a legacy file or scanner source ending in / (a folder)"
    [[ ${f[1]} == - || ${f[1]} =~ ^[A-Za-z0-9][A-Za-z0-9@._-]*(,[A-Za-z0-9][A-Za-z0-9@._-]*)*$ ]] || refuse "a unit that is not a unit name"
    [[ ${f[3]} == - || ${f[3]} =~ ^[A-Za-z0-9_-]+$ ]] || refuse "a status tag that is not a plain word"
    [[ ${f[5]} == - || ${f[5]} =~ ^[A-Za-z_][A-Za-z0-9_]*(,[A-Za-z_][A-Za-z0-9_]*)*$ ]] || refuse "legacy keys that are not env names"
    for r in "${rows[@]}"; do [ "${r%%"$row_sep"*}" != "${f[0]}" ] || refuse "the id ${f[0]} twice"; done
    rows+=("$(IFS="$row_sep"; printf '%s' "${f[*]}")")
  done <"$manifest"
  [ "${#rows[@]}" -gt 0 ] || refuse "no row"
}

# --- read-only Keep migration audit (--audit-keep-migration) ---
append_unique_item() {
  local -n _arr=$1
  local val=$2 existing
  if [ "${#_arr[@]}" -gt 0 ]; then
    for existing in "${_arr[@]}"; do
      [ "$existing" = "$val" ] && return 0
    done
  fi
  _arr+=("$val")
}

is_optional_go_override_env_file() {
  local unit=$1 raw=$2
  [[ $raw == -* ]] || return 1
  raw=${raw#-}
  case "$unit:${raw##*/}" in
    spawn-node-out.service:node-out.env|spawn-node-gw.service:node-gw.env) return 0 ;;
    *) return 1 ;;
  esac
}

json_string_array() {
  local -a non_empty=()
  local item
  for item in "$@"; do [ -n "$item" ] && non_empty+=("$item"); done
  if [ "${#non_empty[@]}" -eq 0 ]; then printf '[]'; else jq -cn '$ARGS.positional' --args -- "${non_empty[@]}"; fi
}

json_records_array() {
  if [ "$#" -eq 0 ]; then printf '[]'; else printf '%s\n' "$@" | jq -s .; fi
}

ok_or_violation() { [ "$1" = true ] && printf ok || printf violation; }
join_csv() {
  local s
  s=$(IFS=,; printf '%s' "$*")
  printf '%s' "${s:--}"
}
record_group_stats() { # <prefix> <unit> <status> <guard_ready>
  local p=$1 u=$2 st=$3 gr=$4
  local -n _tot=${p}_total _keep=${p}_keep _pend=${p}_pending _gr=${p}_guard_ready _names=${p}_unit_names
  _tot=$((_tot + 1))
  [ "$st" = keep_managed ] && _keep=$((_keep + 1))
  [ "$st" = pending_migration ] && _pend=$((_pend + 1))
  [ "$gr" = true ] && _gr=$((_gr + 1))
  append_unique_item _names "$u"
}

has_unescaped_trailing_backslash() {
  local s=$1 bs=0
  while [[ $s == *\\ ]]; do s=${s%\\}; bs=$((bs + 1)); done
  [ $((bs % 2)) -eq 1 ]
}

audit_service_directive() {
  local dir_line=$1 dir_line_no=$2 dir_path=$3 rhs cred_id proxy_rel
  if [[ $dir_line =~ ^LoadCredential[[:space:]]*= ]]; then
    rhs=$(unquote_rhs "$dir_line"); cred_id=$(trim "${rhs%%:*}")
    [ -n "$cred_id" ] && append_unique_item load_creds "$cred_id"
  elif [[ $dir_line =~ ^EnvironmentFile[[:space:]]*= ]]; then
    rhs=$(unquote_rhs "$dir_line")
    [ -n "$rhs" ] && append_unique_item env_files "$rhs"
  elif [[ $dir_line =~ ^Type[[:space:]]*= ]]; then
    rhs=$(unquote_rhs "$dir_line")
    [ -n "$rhs" ] && unit_type=$rhs
  elif [[ $dir_line =~ ^RestartPreventExitStatus[[:space:]]*= ]]; then
    rhs=$(unquote_rhs "$dir_line")
    restart_statuses="${restart_statuses:+$restart_statuses }$rhs"
  elif [[ $dir_line =~ ^Environment[[:space:]]*= ]]; then
    if [[ $dir_line == *"$dead_proxy_literal"* ]]; then
      proxy_ok=false
      append_unique_item proxy_violations "$u"
      proxy_rel=${dir_path#"$audit_dir"/}
      proxy_human_lines+=("PROXY-LINT active $dead_proxy_literal in $u ($proxy_rel:$dir_line_no)")
      proxy_records+=("$(jq -cn --arg unit "$u" --arg file "$proxy_rel" --argjson line "$dir_line_no" \
        --arg dead_literal "$dead_proxy_literal" \
        '{unit: $unit, file: $file, line: $line, dead_proxy_literal: $dead_literal}')")
    fi
  fi
}

process_unit_logical_line() {
  local line
  line=$(trim "$1")
  [ -z "$line" ] && return 0
  if [[ $line == \[?*\] ]]; then
    if [ "$line" = "[Service]" ]; then in_service=1; else in_service=0; fi
    return 0
  fi
  [ "$in_service" -eq 1 ] && audit_service_directive "$line" "$2" "$3"
}

audit_keep_migration() {
  local audit_dir="" u path drop line status ef has_sensitive rhs cred_id
  local raw t in_service phys_line logical logical_start continuing utf8_bom
  local unit_type restart_statuses restart_guard_ready has_78 has_243 st_tok
  local total=0 n_keep=0 n_none=0 n_pending=0 go_checked=false go_ok=true
  local backup_total=0 backup_keep=0 backup_pending=0 backup_guard_ready=0
  local core_total=0 core_keep=0 core_pending=0 core_guard_ready=0
  local path_total=0 path_ok=true ppath pu p_changed p_unit has_pe p_safe
  local sys_checked=false sys_total=0 sys_ok=true spath su proxy_ok=true
  local -a unit_names=() scan_files=() load_creds=() env_files=() suggested_ids=()
  local -a go_violations=() unit_records=() human_lines=()
  local -a backup_unit_names=() core_unit_names=() path_violations=() path_records=()
  local -a sys_violations=() sys_unit_names=() proxy_violations=() proxy_records=() proxy_human_lines=()
  local lc_json ef_json sk_json lc_disp ef_disp sk_disp proxy_violations_disp

  if [ -n "${deploy_units-}" ]; then audit_dir=$deploy_units
  elif [ -n "${CH_UNIT_DIR-}" ] && [ -d "$CH_UNIT_DIR" ]; then audit_dir=$CH_UNIT_DIR
  elif [ -d "$controller/deploy/systemd" ]; then audit_dir=$controller/deploy/systemd
  else audit_dir=$unit_dir
  fi
  [ -d "$audit_dir" ] || { say "audit directory not found: $audit_dir"; exit 2; }
  utf8_bom=$(printf '\357\273\277')

  mapfile -t unit_names < <(
    for path in "$audit_dir"/spawn-*.service; do [ -f "$path" ] && printf '%s\n' "${path##*/}"; done | LC_ALL=C sort -u
  )

  for u in "${unit_names[@]}"; do
    scan_files=("$audit_dir/$u")
    for drop in "$audit_dir/${u}.d"/*.conf; do [ -f "$drop" ] && scan_files+=("$drop"); done

    load_creds=(); env_files=(); unit_type=simple; restart_statuses=""
    for path in "${scan_files[@]}"; do
      in_service=0 phys_line=0 logical="" logical_start=0 continuing=0
      while IFS= read -r raw || [ -n "$raw" ]; do
        phys_line=$((phys_line + 1)); raw=${raw%$'\r'}
        [ "$phys_line" -eq 1 ] && raw=${raw#"$utf8_bom"}
        t=$(trim "$raw")
        case $t in "#"* | ";"*) continue ;; esac
        if [ "$continuing" -eq 0 ]; then
          [ -z "$t" ] && continue
          logical_start=$phys_line
          if has_unescaped_trailing_backslash "$raw"; then logical="${raw%\\} "; continuing=1; continue; fi
          logical=$raw
        elif [ -z "$t" ]; then
          continuing=0
        elif has_unescaped_trailing_backslash "$raw"; then
          logical+="${raw%\\} "; continue
        else
          logical+=$raw; continuing=0
        fi
        process_unit_logical_line "$logical" "$logical_start" "$path"
        logical=""
      done <"$path"
      [ "$continuing" -eq 1 ] && [ -n "$logical" ] && process_unit_logical_line "$logical" "$logical_start" "$path"
    done

    restart_guard_ready=false has_78=0 has_243=0
    for st_tok in $restart_statuses; do
      case $st_tok in 78) has_78=1 ;; 243) has_243=1 ;; esac
    done
    [ "$has_78" -eq 1 ] && [ "$has_243" -eq 1 ] && restart_guard_ready=true

    case $u in
      spawn-node-edge.service|spawn-node-gw.service|spawn-node-out.service)
        go_checked=true
        for path in "${scan_files[@]}"; do
          if grep -qiE 'spawn\.env|DATABASE_URL' "$path" 2>/dev/null; then
            go_ok=false; append_unique_item go_violations "$u"; break
          fi
        done ;;
    esac

    has_sensitive=0
    for ef in "${env_files[@]}"; do
      if ! is_optional_go_override_env_file "$u" "$ef"; then has_sensitive=1; break; fi
    done

    if [ "${#load_creds[@]}" -gt 0 ] && [ "$has_sensitive" -eq 0 ]; then
      status=keep_managed; n_keep=$((n_keep + 1))
    elif [ "${#load_creds[@]}" -eq 0 ] && [ "$has_sensitive" -eq 0 ]; then
      status=no_secrets; n_none=$((n_none + 1))
    else
      status=pending_migration; n_pending=$((n_pending + 1))
    fi
    total=$((total + 1))

    case $u in
      spawn-backup*.service) record_group_stats backup "$u" "$status" "$restart_guard_ready" ;;
      spawn-loop.service|spawn-integrate.service|spawn-maintenance.service|spawn-serve.service|spawn-model-relay.service|spawn-jev-relay.service)
        record_group_stats core "$u" "$status" "$restart_guard_ready" ;;
    esac

    suggested_ids=()
    if [ "$status" = keep_managed ] || [ "$status" = pending_migration ]; then
      for cred_id in "${load_creds[@]}"; do append_unique_item suggested_ids "$cred_id"; done
    fi
    if [ "$status" = pending_migration ]; then
      for ef in "${env_files[@]}"; do
        ef=${ef#-}
        case ${ef##*/} in
          model-relay.env) append_unique_item suggested_ids "deepseek.api-key" ;;
          typesafe.env) append_unique_item suggested_ids "typesafe.api-key" ;;
          node-gateway.env) append_unique_item suggested_ids "spawn-node-gateway.database-url" ;;
          node-edge.env) append_unique_item suggested_ids "spawn-serve.token" ;;
          node-gw.env|node-out.env) ;;
          r2.env|r2-store.env) append_unique_item suggested_ids "r2.credentials" ;;
          spawn.env)
            append_unique_item suggested_ids "spawn.database-url"
            case $u in
              spawn-backup-verify.service)
                for cred_id in spawn.backup-drill-database-url backup.encryption-key r2.credentials; do
                  append_unique_item suggested_ids "$cred_id"
                done ;;
              spawn-backup.service|spawn-backup-bundle.service|spawn-backup-restore-drill*.service)
                append_unique_item suggested_ids "backup.encryption-key"
                append_unique_item suggested_ids "r2.credentials" ;;
              spawn-serve.service|spawn-core.service)
                append_unique_item suggested_ids "spawn-serve.token" ;;
            esac ;;
          *)
            cred_id=${ef##*/}; cred_id=${cred_id%.env}
            [ -n "$cred_id" ] && append_unique_item suggested_ids "${cred_id}.secret" ;;
        esac
      done
    fi

    lc_json=$(json_string_array ${load_creds[@]+"${load_creds[@]}"})
    ef_json=$(json_string_array ${env_files[@]+"${env_files[@]}"})
    sk_json=$(json_string_array ${suggested_ids[@]+"${suggested_ids[@]}"})
    unit_records+=("$(jq -cn --arg unit "$u" --arg status "$status" --arg unit_type "$unit_type" \
      --argjson rgr "$restart_guard_ready" --argjson lc "$lc_json" --argjson ef "$ef_json" --argjson sk "$sk_json" \
      '{unit: $unit, status: $status, unit_type: $unit_type, restart_guard_ready: $rgr, load_credentials: $lc, env_files: $ef, suggested_keep_ids: $sk}')")

    human_lines+=("$(printf '%-18s %-42s LoadCredential=%-18s EnvironmentFile=%-44s suggested=%s' \
      "$status" "$u" "$(join_csv ${load_creds[@]+"${load_creds[@]}"})" \
      "$(join_csv ${env_files[@]+"${env_files[@]}"})" "$(join_csv ${suggested_ids[@]+"${suggested_ids[@]}"})")")
  done

  for ppath in "$audit_dir"/spawn-*.path; do
    [ -f "$ppath" ] || continue
    pu=${ppath##*/} p_changed="" p_unit="" has_pe=false p_safe=true
    while IFS= read -r line || [ -n "$line" ]; do
      line=$(trim "$line")
      case $line in "" | "#"* | ";"*) continue ;; esac
      if [[ $line =~ ^PathExists[[:space:]]*= ]]; then has_pe=true
      elif [[ $line =~ ^PathChanged[[:space:]]*= ]]; then p_changed=$(unquote_rhs "$line")
      elif [[ $line =~ ^Unit[[:space:]]*= ]]; then p_unit=$(unquote_rhs "$line")
      fi
    done <"$ppath"
    if [ "$has_pe" = true ] || [[ $p_changed != /run/keep/* ]] || [ -z "$p_unit" ]; then
      p_safe=false; path_ok=false
      [ "$has_pe" = true ] && append_unique_item path_violations "$pu"
    fi
    path_total=$((path_total + 1))
    path_records+=("$(jq -cn --arg unit "$pu" --arg path_changed "$p_changed" --arg target_unit "$p_unit" \
      --argjson safe "$p_safe" '{unit: $unit, path_changed: $path_changed, target_unit: $target_unit, safe: $safe}')")
  done

  if [ -d "$audit_dir/system" ]; then
    for spath in "$audit_dir/system"/spawn-*.service; do
      [ -f "$spath" ] || continue
      sys_checked=true; sys_total=$((sys_total + 1)); su="system/${spath##*/}"
      append_unique_item sys_unit_names "$su"
      if grep -qiE '^[[:space:]]*EnvironmentFile[[:space:]]*=|DATABASE_URL|r2\.env|r2-store\.env|spawn\.env' "$spath" 2>/dev/null; then
        sys_ok=false; append_unique_item sys_violations "$su"
      fi
    done
  fi

  if [ "$audit_json" -eq 1 ]; then
    json_records_array ${unit_records[@]+"${unit_records[@]}"} | jq \
      --arg audit_dir "$audit_dir" --arg proxy_literal "$dead_proxy_literal" \
      --argjson total "$total" --argjson keep_managed "$n_keep" --argjson no_secrets "$n_none" --argjson pending_migration "$n_pending" \
      --argjson go_checked "$go_checked" --argjson go_ok "$go_ok" --argjson go_violations "$(json_string_array ${go_violations[@]+"${go_violations[@]}"})" \
      --argjson backup_total "$backup_total" --argjson backup_keep "$backup_keep" --argjson backup_pending "$backup_pending" \
      --argjson backup_guard_ready "$backup_guard_ready" --argjson backup_units "$(json_string_array ${backup_unit_names[@]+"${backup_unit_names[@]}"})" \
      --argjson core_total "$core_total" --argjson core_keep "$core_keep" --argjson core_pending "$core_pending" \
      --argjson core_guard_ready "$core_guard_ready" --argjson core_units "$(json_string_array ${core_unit_names[@]+"${core_unit_names[@]}"})" \
      --argjson path_total "$path_total" --argjson path_ok "$path_ok" \
      --argjson path_exists_violations "$(json_string_array ${path_violations[@]+"${path_violations[@]}"})" \
      --argjson path_records "$(json_records_array ${path_records[@]+"${path_records[@]}"})" \
      --argjson sys_checked "$sys_checked" --argjson sys_total "$sys_total" --argjson sys_ok "$sys_ok" \
      --argjson sys_violations "$(json_string_array ${sys_violations[@]+"${sys_violations[@]}"})" \
      --argjson sys_units "$(json_string_array ${sys_unit_names[@]+"${sys_unit_names[@]}"})" \
      --argjson proxy_ok "$proxy_ok" \
      --argjson proxy_violations "$(json_string_array ${proxy_violations[@]+"${proxy_violations[@]}"})" \
      --argjson proxy_records "$(json_records_array ${proxy_records[@]+"${proxy_records[@]}"})" \
      '{
        audit_dir: $audit_dir,
        counts: {total: $total, keep_managed: $keep_managed, no_secrets: $no_secrets, pending_migration: $pending_migration},
        go_units_pg_isolation: {checked: $go_checked, ok: $go_ok, violations: $go_violations},
        proxy_topology: {dead_proxy_literal: $proxy_literal, ok: $proxy_ok, violations: $proxy_violations, records: $proxy_records},
        backup_units: {total: $backup_total, keep_managed: $backup_keep, pending_migration: $backup_pending, restart_guard_ready: $backup_guard_ready, units: $backup_units},
        core_daemon_units: {total: $core_total, keep_managed: $core_keep, pending_migration: $core_pending, restart_guard_ready: $core_guard_ready, units: $core_units},
        staged_path_units: {total: $path_total, ok: $path_ok, path_exists_violations: $path_exists_violations, units: $path_records},
        system_units_audit: {checked: $sys_checked, total: $sys_total, ok: $sys_ok, violations: $sys_violations, units: $sys_units},
        units: .
      }'
  else
    say "keep migration audit ($audit_dir):"
    for line in "${human_lines[@]}"; do printf '  %s\n' "$line"; done
    printf 'summary: total=%d keep_managed=%d no_secrets=%d pending_migration=%d go_units_pg_isolation=%s\n' \
      "$total" "$n_keep" "$n_none" "$n_pending" "$(ok_or_violation "$go_ok")"
    printf 'summary_k3: backup_units=%d/%d(restart_guard_ready=%d) staged_path_units=%d(%s) system_units=%d(%s)\n' \
      "$backup_keep" "$backup_total" "$backup_guard_ready" \
      "$path_total" "$(ok_or_violation "$path_ok")" "$sys_total" "$(ok_or_violation "$sys_ok")"
    printf 'summary_k4: core_daemon_units=%d/%d(restart_guard_ready=%d)\n' "$core_keep" "$core_total" "$core_guard_ready"
    printf 'summary_proxy: dead_proxy=%s %s violations=%s\n' \
      "$dead_proxy_literal" "$(ok_or_violation "$proxy_ok")" "$(join_csv ${proxy_violations[@]+"${proxy_violations[@]}"})"
    for line in "${proxy_human_lines[@]}"; do printf '  %s\n' "$line"; done
  fi
  [ "$proxy_ok" = true ] && [ "$go_ok" = true ] && [ "$path_ok" = true ] && [ "$sys_ok" = true ]
}

case $mode in
  validate) load_and_validate_manifest; say "manifest ok: ${#rows[@]} row(s) valid ($manifest)"; exit 0 ;;
  audit) audit_keep_migration; exit $? ;;
esac

load_and_validate_manifest

declare -A why=() unit_text=()
fault() { why[$1|$2]=$3; }
add() { printf '%s' "${1:+$1; }$2"; }

spawn_units=()
while read -r u _; do
  [[ $u == spawn-* ]] || continue
  spawn_units+=("$u")
  unit_text[$u]=$(systemctl --user cat "$u" 2>/dev/null)
done < <(systemctl --user list-unit-files --no-legend 'spawn-*' 2>/dev/null | sort)

check_row() {
  local id=$1 unit=$2 health_url=$3 tag=$4 legacy=$5 keys=$6 scanner=$7 legacy_raw=${8-}
  local file=$keep_dir/$id in_grace="" up active failed_state code started started_s delivered_s inv newest
  local loaded digest_mismatch delivered_digest loaded_digest legacy_why="" named="" own u ru unit_type down_msg="" fpath k base
  local -a jsel codes row_units=() down_reasons=()

  if [ ! -f "$file" ] || [ ! -s "$file" ] || [ "$(stat -c %a "$file" 2>/dev/null)" != 600 ]; then
    up=$(uptime_s)
    if [ "$up" -gt "$grace" ]; then
      fault "$id" delivery_missing "$file absent, empty or not mode 600; host up ${up}s (grace ${grace}s)"
    else
      say "$file not delivered yet; host up ${up}s, within the boot grace (${grace}s)"
      in_grace=1
    fi
  fi

  if [ "$unit" != - ]; then
    IFS=',' read -r -a row_units <<<"$unit"
    code=200
    [ "$health_url" = - ] || code=$(probe_health_url "$health_url")
    for ru in "${row_units[@]}"; do
      own=${unit_text[$ru]-}
      [ -n "$own" ] || own=$(systemctl --user cat "$ru" 2>/dev/null)
      unit_type=$(systemctl --user show "$ru" -p Type --value 2>/dev/null)
      if [ -z "$unit_type" ] && [ -n "$own" ] &&
         grep -qiE '^[[:space:]]*Type[[:space:]]*=[[:space:]]*oneshot([[:space:]]|$)' <<<"$own"; then
        unit_type=oneshot
      fi
      active=$(systemctl --user is-active "$ru" 2>/dev/null)
      failed_state=$(systemctl --user is-failed "$ru" 2>/dev/null)
      if [ "$unit_type" = oneshot ]; then
        if [ "$active" = failed ] || [ "$failed_state" = failed ]; then down_reasons+=("$ru is ${active:-failed}"); fi
      elif [ "$active" != active ]; then
        down_reasons+=("$ru is ${active:-unknown}")
      fi

      if [ "$active" = active ] && [ -s "$file" ]; then
        loaded=$(loaded_credential_path "$ru" "$id")
        digest_mismatch="" delivered_digest="" loaded_digest=""
        if [ -n "$loaded" ]; then
          delivered_digest=$(sha256_hex "$file")
          loaded_digest=$(sha256_hex "$loaded")
          if [ -n "$delivered_digest" ] && [ -n "$loaded_digest" ] && [ "$delivered_digest" != "$loaded_digest" ]; then
            digest_mismatch=1
            fault "$id" not_loaded \
              "delivered credential digest ${delivered_digest:0:16} differs from the $ru loaded credential digest ${loaded_digest:0:16}: $(
                printf '%s' 'the running unit holds a pre-rotation key; the spawn-jev-relay.path reload chain restarts it on Keep writes'
              )"
          fi
        fi
        if [ -z "$digest_mismatch" ] && { [ -z "$loaded" ] || [ -z "$delivered_digest" ] || [ -z "$loaded_digest" ]; }; then
          started=$(systemctl --user show "$ru" -p ExecMainStartTimestamp --value 2>/dev/null)
          started_s=$(date -d "$started" +%s 2>/dev/null || echo 0)
          delivered_s=$(stat -c %Y "$file" 2>/dev/null || echo 0)
          if [ "$started_s" -gt 0 ] && [ $((delivered_s - started_s)) -gt 60 ]; then
            fault "$id" not_loaded \
              "$file delivered $((delivered_s - started_s))s after $ru started (loaded credential digest unavailable; mtime fallback)"
          fi
        fi
      fi

      if [ "$tag" != - ]; then
        inv=$(systemctl --user show "$ru" -p InvocationID --value 2>/dev/null)
        if [ -n "$inv" ]; then jsel=("_SYSTEMD_INVOCATION_ID=$inv"); else jsel=(-u "$ru" -n 400); fi
        mapfile -t codes < <(journalctl --user "${jsel[@]}" -o cat --no-pager 2>/dev/null |
          sed -n "s/^$tag: \([0-9][0-9][0-9]\) .*/\1/p" | tail -n 3)
        if [ "${#codes[@]}" -gt 0 ]; then
          newest=${codes[${#codes[@]}-1]}
          case $newest in 401|403) fault "$id" auth_failure "the newest relayed call answered $newest" ;; esac
          if [ "${#codes[@]}" -eq 3 ] && ! printf '%s\n' "${codes[@]}" | grep -qx 200; then
            fault "$id" call_failure "the 3 newest relayed calls answered ${codes[*]}"
          fi
        fi
      fi
    done

    if [ "${#down_reasons[@]}" -gt 0 ] || [ "$code" != 200 ]; then
      if [ -n "$in_grace" ]; then
        say "$unit is ${active:-unknown}, waiting for its key within the boot grace"
      else
        if [ "${#down_reasons[@]}" -gt 0 ]; then
          down_msg=$(IFS='; '; printf '%s' "${down_reasons[*]}")
        elif [ "${#row_units[@]}" -eq 1 ]; then
          down_msg="${row_units[0]} is ${active:-unknown}"
        fi
        if [ "$health_url" != - ] && [ "$code" != 200 ]; then
          down_msg="${down_msg:+$down_msg; }$(health_url_label "$health_url") answered ${code:-nothing}"
        fi
        fault "$id" service_down "$down_msg"
      fi
    fi
  fi

  if [ "$legacy" != - ]; then
    [ -e "$legacy" ] && legacy_why="$legacy exists"
    base=${legacy##*/}
    for fpath in "$unit_dir"/*.service "$unit_dir"/*.path "$unit_dir"/*.d/*.conf; do
      [ -f "$fpath" ] || continue
      if awk -v b="$base" '!/^[[:space:]]*[#;]/ && index($0, b) { found=1; exit } END { exit !found }' "$fpath" 2>/dev/null ||
         unit_has_legacy_env_file "$(cat "$fpath" 2>/dev/null)" "$legacy" "$legacy_raw"; then
        named="${named}${fpath} "
      fi
    done
    [ -n "$named" ] && legacy_why=$(add "$legacy_why" "units naming $base: $named")
    for u in "${spawn_units[@]}"; do
      unit_has_legacy_env_file "${unit_text[$u]}" "$legacy" "$legacy_raw" &&
        legacy_why=$(add "$legacy_why" "$u has an EnvironmentFile= naming $base")
    done
  fi
  if [ "$keys" != - ]; then
    for u in "${spawn_units[@]}"; do
      for k in ${keys//,/ }; do
        grep -qE "^[[:space:]]*Environment[[:space:]]*=(.*[[:space:]\"])?$k=" <<<"${unit_text[$u]}" &&
          legacy_why=$(add "$legacy_why" "$u sets $k by Environment=")
      done
    done
  fi
  if [ "$unit" != - ]; then
    for ru in "${row_units[@]}"; do
      own=${unit_text[$ru]-}
      [ -n "$own" ] || own=$(systemctl --user cat "$ru" 2>/dev/null)
      if [ -n "$own" ]; then
        grep -qE '^[[:space:]]*EnvironmentFile[[:space:]]*=' <<<"$own" &&
          legacy_why=$(add "$legacy_why" "$ru has an EnvironmentFile=")
        grep -q "^LoadCredential=${id//./\\.}:" <<<"$own" ||
          legacy_why=$(add "$legacy_why" "$ru has no LoadCredential=$id")
      fi
    done
  fi
  [ -n "$legacy_why" ] && fault "$id" legacy_env "$legacy_why"

  if [ "$scanner" != - ] && [ ! -e "$scanner" ] && [ ! -s "$file" ]; then
    if [ -n "$in_grace" ]; then
      say "the scanner source $scanner and $file are both missing, within the boot grace"
    else
      fault "$id" scanner_source "the scanner source $scanner and $file are both missing: every value scan refuses"
    fi
  fi
  [ -z "$in_grace" ] || return 0
  for c in $cred_classes; do [ -z "${why[$id|$c]-}" ] || return 0; done
  if [ "$unit" = - ]; then say "ok: $id delivered, no legacy env"
  elif [ "$health_url" = - ]; then say "ok: $id delivered, loaded by $unit, no legacy env"
  else say "ok: $id delivered, loaded by $unit, healthz 200, no legacy env"
  fi
}

first=1
for row in "${rows[@]}"; do
  IFS="$row_sep" read -r id unit health_url tag legacy keys scanner <<<"$row"
  legacy_raw=$legacy
  [ "$legacy" = - ] || legacy=$(home_path "$legacy")
  [ "$scanner" = - ] || scanner=$(home_path "$scanner")
  if [ -n "$first" ]; then
    legacy=${CH_LEGACY_FILE:-$legacy}
    if [ "$health_url" != - ] && [ -n "${CH_HEALTH_URL-}" ]; then
      valid_health_url "$CH_HEALTH_URL" || refuse "CH_HEALTH_URL is not http(s):// or unix://<socket>|<path>"
      health_url=$CH_HEALTH_URL
    fi
    first=""
  fi
  check_row "$id" "$unit" "$health_url" "$tag" "$legacy" "$keys" "$scanner" "$legacy_raw"
done

# --- host-wide checks: unit drift, Go front PG isolation, Keep K2b static files ---
subjects=()
for row in "${rows[@]}"; do subjects+=("${row%%"$row_sep"*}"); done
host_classes=""
go_units=(spawn-node-edge.service spawn-node-gw.service spawn-node-out.service)
check_go_units=""

if [ -n "$deploy_units" ]; then
  if [ -d "$deploy_units" ]; then
    drift=""
    for src in "$deploy_units"/spawn-*; do
      [ -f "$src" ] && [ -f "$unit_dir/${src##*/}" ] || continue
      cmp -s -- "$src" "$unit_dir/${src##*/}" || drift="$drift ${src##*/}"
    done
    [ -z "$drift" ] && say "ok: installed spawn-* units match $deploy_units" ||
      fault "$host_subject" unit_drift "installed units differing from $deploy_units:$drift"
    host_classes=unit_drift check_go_units=1
  else
    say "no folder $deploy_units (CH_DEPLOY_SYSTEMD_DIR): unit drift not checked"
  fi
fi

if [ -z "$check_go_units" ]; then
  for gu in "${go_units[@]}"; do
    if [ -f "$unit_dir/$gu" ] || [ -n "${unit_text[$gu]-}" ]; then check_go_units=1; break; fi
    for drop in "$unit_dir/${gu}.d"/*.conf; do
      if [ -f "$drop" ]; then check_go_units=1; break 2; fi
    done
  done
fi

if [ -n "$check_go_units" ]; then
  pg_leaks=""
  note_pg_leak() { case " $pg_leaks " in *" $1 "*) ;; *) pg_leaks="$pg_leaks $1" ;; esac; }
  for gu in "${go_units[@]}"; do
    [ -n "$deploy_units" ] && [ -f "$deploy_units/$gu" ] && grep -qiE 'spawn\.env|DATABASE_URL' "$deploy_units/$gu" && note_pg_leak "deploy/$gu"
    [ -f "$unit_dir/$gu" ] && grep -qiE 'spawn\.env|DATABASE_URL' "$unit_dir/$gu" && note_pg_leak "installed/$gu"
    for drop in "$unit_dir/${gu}.d"/*.conf; do
      [ -f "$drop" ] && grep -qiE 'spawn\.env|DATABASE_URL' "$drop" && note_pg_leak "dropin/$gu/${drop##*/}"
    done
    [ -n "${unit_text[$gu]-}" ] && grep -qiE 'spawn\.env|DATABASE_URL' <<<"${unit_text[$gu]}" && note_pg_leak "unit/$gu"
  done
  [ -z "$pg_leaks" ] && say "ok: Go front units (spawn-node-{edge,gw,out}) contain zero spawn.env or DATABASE_URL" ||
    fault "$host_subject" go_unit_pg_isolation "Go front units referencing spawn.env or DATABASE_URL:$pg_leaks"
  host_classes=${host_classes:+$host_classes }go_unit_pg_isolation
fi

k2b_static_files=(orb.spawn.env gcp-edge.spawn.env spawn.r2.env orb.spawn.r2-store.env spawn.backup.key.k1 spawn.backup.key.k2)
k2b_present=0 k2b_bad=""
for kf in "${k2b_static_files[@]}"; do
  kpath="$keep_dir/$kf"
  if [ -e "$kpath" ] || [ -L "$kpath" ]; then
    k2b_present=1
    if [ -L "$kpath" ] || [ ! -f "$kpath" ] || [ ! -s "$kpath" ] || [ "$(stat -c %a "$kpath" 2>/dev/null)" != 600 ]; then
      k2b_bad="${k2b_bad:+$k2b_bad }$kf"
    fi
  fi
done
if [ "$k2b_present" -eq 1 ]; then
  [ -z "$k2b_bad" ] && say "ok: Keep K2b static files in $keep_dir are regular non-empty mode 0600" ||
    fault "$host_subject" keep_k2b_static "Keep K2b static files in $keep_dir not regular/non-empty/mode 0600: $k2b_bad"
  host_classes=${host_classes:+$host_classes }keep_k2b_static
fi

[ -z "$host_classes" ] || subjects+=("$host_subject")
classes_of() { if [ "$1" = "$host_subject" ]; then echo "$host_classes"; else echo "$cred_classes"; fi; }

for s in "${subjects[@]}"; do
  for c in $(classes_of "$s"); do [ -n "${why[$s|$c]-}" ] && say "FAULT $c: $s: ${why[$s|$c]}"; done
done

# --- alert store reconciliation ---
db_ready=""
db_open() {
  [ -n "${CH_FAKE_ALERTS-}" ] && return 0
  [ -z "$db_ready" ] || return 0
  if [ -z "${SPAWN_DATABASE_URL-}" ] || [ ! -f "$controller/scripts/pg-url.sh" ]; then
    say "no SPAWN_DATABASE_URL: no alert raised or cleared"; return 1
  fi
  # shellcheck source=scripts/pg-url.sh
  . "$controller/scripts/pg-url.sh"
  if ! pg_url_export "$SPAWN_DATABASE_URL"; then
    say "SPAWN_DATABASE_URL is not one postgres URL: no alert raised or cleared"; return 1
  fi
  PGDATABASE=$pg_url_database; export PGDATABASE; unset SPAWN_DATABASE_URL; db_ready=1
}
alert_record() {
  if [ -n "${CH_FAKE_ALERTS-}" ]; then printf 'RECORD %s\n' "$1" >>"$CH_FAKE_ALERTS"; return 0; fi
  psql -X -At -q -v ON_ERROR_STOP=1 -v r="$1" -c "select spawn_alert_record(:'r'::jsonb);"
}
open_alerts() {
  if [ -n "${CH_FAKE_ALERTS-}" ]; then sed -n 's/^OPEN //p' "$CH_FAKE_ALERTS" 2>/dev/null; return 0; fi
  psql -X -At -q -v ON_ERROR_STOP=1 -v s="$1" -v k="$kind" \
    -c "select key from spawn_alerts where kind = :'k' and subject = :'s' and state = 'open' order by key;"
}

db_open || exit 0
for subject in "${subjects[@]}"; do
  if ! open=$(open_alerts "$subject"); then
    say "the alerts of $subject could not be read: none raised or cleared"; continue
  fi
  for c in $(classes_of "$subject"); do
    prefix="$kind:$subject:$c:"
    mine=$(while IFS= read -r k; do
      [[ $k == "$prefix"* && ${k#"$prefix"} =~ ^[0-9]+$ ]] && printf '%s\n' "$k"
    done <<<"$open")
    if [ -n "${why[$subject|$c]-}" ]; then
      [ -n "$mine" ] && continue
      key="$prefix$(date +%s)"
      if alert_record "$(jq -cn --arg key "$key" --arg kind "$kind" --arg subject "$subject" --arg c "$c" \
        --arg text "$subject: ${why[$subject|$c]}" \
        '{type: "alert.fired", key: $key, kind: $kind, subject: $subject, evidence: {class: $c}, text: $text, notice: false}')" >/dev/null; then
        say "alert fired: $key"
      else
        say "alert $key could not be recorded"
      fi
    else
      while IFS= read -r key; do
        [ -n "$key" ] || continue
        if alert_record "$(jq -cn --arg key "$key" --arg kind "$kind" --arg subject "$subject" --arg c "$c" \
          '{type: "alert.cleared", key: $key, kind: $kind, subject: $subject, evidence: {class: $c}}')" >/dev/null; then
          say "alert cleared: $key"
        else
          say "alert $key could not be cleared"
        fi
      done <<<"$mine"
    fi
  done
done
exit 0
