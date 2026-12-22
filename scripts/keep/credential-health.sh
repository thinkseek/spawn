#!/bin/bash
# credential-health: level-triggered health check over credentials.manifest, plus
# read-only --audit-keep-migration [--json] and --validate-manifest <path>.
# Never prints or records secret bytes. Exits 0 ok, 1 audit violation, 2 usage/manifest error.
set -u
kind=credential_health host_subject=spawn-units row_sep=$'\x1f'
here=$(cd "$(dirname "$0")" && pwd)
controller=$(cd "$here/../.." && pwd)
manifest=${CH_MANIFEST:-$here/credentials.manifest}
keep_dir=${CH_KEEP_DIR:-/run/keep}
unit_dir=${CH_UNIT_DIR:-$HOME/.config/systemd/user}
cred_root=${CH_CREDENTIALS_ROOT:-${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/credentials}
grace=${CH_BOOT_GRACE_S:-900}
deploy_units=${CH_DEPLOY_SYSTEMD_DIR-}
cred_classes="delivery_missing not_loaded service_down auth_failure call_failure legacy_env scanner_source"

say() { printf 'credential-health: %s\n' "$*"; }
refuse() { say "$* (in $manifest): nothing checked"; exit 2; }
usage_error() { say "$* (usage: credential-health.sh [--audit-keep-migration [--json] | --validate-manifest <path>])"; exit 2; }

mode=check audit_json=0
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
home_path() { case $1 in \~/*) printf '%s\n' "$HOME/${1#\~/}" ;; *) printf '%s\n' "$1" ;; esac; }
trim() { local s=$1; s=${s#"${s%%[![:space:]]*}"}; printf '%s' "${s%"${s##*[![:space:]]}"}"; }
unquote_rhs() { local r; r=$(trim "${1#*=}"); r=${r#\"}; r=${r%\"}; trim "$r"; }
sha256_hex() { sha256sum -- "$1" 2>/dev/null | awk '{ print $1 }'; }
valid_health_url() { [[ $1 == - || $1 =~ ^https?://[^[:space:]]+$ || $1 =~ ^unix://(/|~/|%t/)[^[:space:]|]+\|/[^[:space:]|]*$ ]]; }

probe_health_url() {
  local u=$1 rest sock hp code="" rt=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
  if [[ $u == unix://* ]]; then
    rest=${u#unix://}; sock=${rest%%|*}; hp=${rest#*|}
    case $sock in \~/*) sock="$HOME/${sock#\~/}" ;; "%t/"*) sock="$rt/${sock#"%t/"}" ;; esac
    if [ "$sock" = "$rest" ] || [ -z "$sock" ] || [[ $hp != /* ]] || [ -L "$sock" ] || [ ! -S "$sock" ]; then
      printf '000'; return 0
    fi
    code=$(curl -s -m 5 --connect-timeout 5 --unix-socket "$sock" -o /dev/null -w '%{http_code}' -- "http://localhost$hp" 2>/dev/null) || true
  else
    code=$(curl -s -m 5 --connect-timeout 5 -o /dev/null -w '%{http_code}' -- "$u" 2>/dev/null) || true
  fi
  [[ $code =~ ^[0-9]{3}$ ]] && printf '%s' "$code" || printf '000'
}

health_url_label() {
  case $1 in
    unix://*\|*) printf '%s' "${1#*|}" ;;
    http://* | https://*) local r=${1#*://}; [[ $r == */* ]] && printf '/%s' "${r#*/}" || printf '/' ;;
    *) printf '/healthz' ;;
  esac
}

unit_has_legacy_env_file() {
  local text=$1 leg=$2 leg_raw=${3-} base=${2##*/} leg_raw_exp line rhs
  leg_raw_exp=$(home_path "$leg_raw")
  while IFS= read -r line; do
    line=$(trim "$line"); [[ $line =~ ^EnvironmentFile[[:space:]]*= ]] || continue
    rhs=$(unquote_rhs "$line"); rhs=${rhs#-}
    case $rhs in "%h/"*) rhs="$HOME/${rhs#"%h/"}" ;; \~/*) rhs="$HOME/${rhs#\~/}" ;; esac
    if [ "$rhs" = "$leg" ] || [ "$rhs" = "$leg_raw" ] || [ "$rhs" = "$leg_raw_exp" ] || { [ -n "$base" ] && [ "${rhs##*/}" = "$base" ]; }; then
      return 0
    fi
  done <<<"$text"
  return 1
}

rows=()
load_and_validate_manifest() {
  local line i r; local -a f
  rows=()
  [ -f "$manifest" ] && [ -r "$manifest" ] || refuse "no readable manifest file"
  while IFS= read -r line || [ -n "$line" ]; do
    case $(trim "$line") in "" | "#"*) continue ;; esac
    [[ $line != *"#"* ]] || refuse "a '#' inside a row (a comment goes on a line of its own)"
    IFS='|' read -r -a f <<<"$line"
    if [ "${#f[@]}" = 8 ] && [[ $(trim "${f[2]}") == unix://* ]] && [[ $(trim "${f[3]}") == /* ]]; then
      f=("${f[0]}" "${f[1]}" "$(trim "${f[2]}")|$(trim "${f[3]}")" "${f[4]}" "${f[5]}" "${f[6]}" "${f[7]}")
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

audit_keep_migration() {
  local audit_dir=""
  if [ -n "${deploy_units-}" ]; then audit_dir=$deploy_units
  elif [ -n "${CH_UNIT_DIR-}" ] && [ -d "$CH_UNIT_DIR" ]; then audit_dir=$CH_UNIT_DIR
  elif [ -d "$controller/deploy/systemd" ]; then audit_dir=$controller/deploy/systemd
  else audit_dir=$unit_dir
  fi
  [ -d "$audit_dir" ] || { say "audit directory not found: $audit_dir"; exit 2; }
  python3 -I - "$audit_dir" "$audit_json" <<'PY'
import glob, json, os, re, sys
audit_dir, as_json = sys.argv[1], sys.argv[2] == "1"
DEAD_PROXY = "127.0.0.1:10801"
GO_UNITS = {"spawn-node-edge.service", "spawn-node-gw.service", "spawn-node-out.service"}
CORE_UNITS = {"spawn-loop.service", "spawn-integrate.service", "spawn-maintenance.service",
              "spawn-serve.service", "spawn-model-relay.service", "spawn-jev-relay.service"}
OPT_ENV = {("spawn-node-out.service", "node-out.env"), ("spawn-node-gw.service", "node-gw.env")}
ENV_MAP = {"model-relay.env": "deepseek.api-key", "typesafe.env": "typesafe.api-key",
           "node-gateway.env": "spawn-node-gateway.database-url", "node-edge.env": "spawn-serve.token",
           "r2.env": "r2.credentials", "r2-store.env": "r2.credentials"}
PG_RE = re.compile(r"spawn\.env|DATABASE_URL", re.I)
SYS_RE = re.compile(r"^[ \t]*EnvironmentFile[ \t]*=|DATABASE_URL|r2\.env|r2-store\.env|spawn\.env", re.I | re.M)

def add_u(lst, v):
    if v and v not in lst: lst.append(v)
def unq(line):
    r = line.split("=", 1)[1].strip()
    return r[1:-1].strip() if len(r) >= 2 and r[0] == '"' == r[-1] else r
def logical_lines(path):
    out, buf, start, cont = [], "", 0, False
    raw_lines = open(path, encoding="utf-8", errors="replace").read().splitlines()
    for i, raw in enumerate(raw_lines, 1):
        if i == 1 and raw.startswith("\ufeff"): raw = raw[1:]
        t = raw.strip()
        if t.startswith(("#", ";")): continue
        bs = len(raw) - len(raw.rstrip("\\"))
        trail = bs % 2 == 1
        if not cont:
            if not t: continue
            start = i
            if trail: buf, cont = raw[:-1] + " ", True; continue
            buf = raw
        elif not t: cont = False
        elif trail: buf += raw[:-1] + " "; continue
        else: buf += raw; cont = False
        out.append((start, buf.strip())); buf = ""
    if cont and buf.strip(): out.append((start, buf.strip()))
    return out

units_out, human, go_viol, proxy_viol, proxy_recs, proxy_human = [], [], [], [], [], []
counts = {"total": 0, "keep_managed": 0, "no_secrets": 0, "pending_migration": 0}
grp = {k: {"total": 0, "keep_managed": 0, "pending_migration": 0, "restart_guard_ready": 0, "units": []}
       for k in ("backup", "core")}
go_checked = False
for path in sorted(p for p in glob.glob(os.path.join(audit_dir, "spawn-*.service")) if os.path.isfile(p)):
    u = os.path.basename(path)
    scans = [path] + sorted(p for p in glob.glob(os.path.join(audit_dir, u + ".d", "*.conf")) if os.path.isfile(p))
    lc, ef, utype, rstat = [], [], "simple", []
    for sp in scans:
        in_svc = False
        for ln, line in logical_lines(sp):
            if line.startswith("[") and line.endswith("]"): in_svc = (line == "[Service]"); continue
            if not in_svc or "=" not in line: continue
            k = line.split("=", 1)[0].strip()
            if k == "LoadCredential": add_u(lc, unq(line).split(":", 1)[0].strip())
            elif k == "EnvironmentFile": add_u(ef, unq(line))
            elif k == "Type": utype = unq(line) or utype
            elif k == "RestartPreventExitStatus": rstat.extend(unq(line).split())
            elif k == "Environment" and DEAD_PROXY in line:
                add_u(proxy_viol, u)
                rel = os.path.relpath(sp, audit_dir)
                proxy_human.append(f"PROXY-LINT active {DEAD_PROXY} in {u} ({rel}:{ln})")
                proxy_recs.append({"unit": u, "file": rel, "line": ln, "dead_proxy_literal": DEAD_PROXY})
    rgr = "78" in rstat and "243" in rstat
    if u in GO_UNITS:
        go_checked = True
        if any(PG_RE.search(open(sp, encoding="utf-8", errors="replace").read()) for sp in scans):
            add_u(go_viol, u)
    has_sens = any(not (e.startswith("-") and (u, os.path.basename(e[1:])) in OPT_ENV) for e in ef)
    status = "keep_managed" if (lc and not has_sens) else ("no_secrets" if not lc and not has_sens else "pending_migration")
    counts["total"] += 1; counts[status] += 1
    for gk, pred in (("backup", u.startswith("spawn-backup")), ("core", u in CORE_UNITS)):
        if pred:
            g = grp[gk]; g["total"] += 1; g["restart_guard_ready"] += int(rgr); add_u(g["units"], u)
            if status in ("keep_managed", "pending_migration"): g[status] += 1
    sugg = list(lc) if status != "no_secrets" else []
    if status == "pending_migration":
        for e in ef:
            bn = os.path.basename(e.lstrip("-"))
            if bn in ("node-gw.env", "node-out.env"): continue
            if bn in ENV_MAP: add_u(sugg, ENV_MAP[bn])
            elif bn == "spawn.env":
                add_u(sugg, "spawn.database-url")
                if u == "spawn-backup-verify.service":
                    for x in ("spawn.backup-drill-database-url", "backup.encryption-key", "r2.credentials"): add_u(sugg, x)
                elif u in ("spawn-backup.service", "spawn-backup-bundle.service") or u.startswith("spawn-backup-restore-drill"):
                    for x in ("backup.encryption-key", "r2.credentials"): add_u(sugg, x)
                elif u in ("spawn-serve.service", "spawn-core.service"): add_u(sugg, "spawn-serve.token")
            elif bn.removesuffix(".env"): add_u(sugg, bn.removesuffix(".env") + ".secret")
    units_out.append({"unit": u, "status": status, "unit_type": utype, "restart_guard_ready": rgr,
                      "load_credentials": lc, "env_files": ef, "suggested_keep_ids": sugg})
    human.append(f"{status:<18s} {u:<42s} LoadCredential={','.join(lc) or '-':<18s} EnvironmentFile={','.join(ef) or '-':<44s} suggested={','.join(sugg) or '-'}")

path_recs, path_viol, path_ok = [], [], True
for pp in sorted(p for p in glob.glob(os.path.join(audit_dir, "spawn-*.path")) if os.path.isfile(p)):
    pu, pc, pt, has_pe = os.path.basename(pp), "", "", False
    for raw in open(pp, encoding="utf-8", errors="replace"):
        t = raw.strip()
        if not t or t.startswith(("#", ";")) or "=" not in t: continue
        k = t.split("=", 1)[0].strip()
        if k == "PathExists": has_pe = True
        elif k == "PathChanged": pc = unq(t)
        elif k == "Unit": pt = unq(t)
    safe = (not has_pe) and pc.startswith("/run/keep/") and bool(pt)
    if not safe: path_ok = False
    if has_pe: add_u(path_viol, pu)
    path_recs.append({"unit": pu, "path_changed": pc, "target_unit": pt, "safe": safe})

sys_units, sys_viol, sys_checked = [], [], False
sys_dir = os.path.join(audit_dir, "system")
if os.path.isdir(sys_dir):
    for sp in sorted(p for p in glob.glob(os.path.join(sys_dir, "spawn-*.service")) if os.path.isfile(p)):
        sys_checked = True; su = "system/" + os.path.basename(sp); add_u(sys_units, su)
        if SYS_RE.search(open(sp, encoding="utf-8", errors="replace").read()): add_u(sys_viol, su)

go_ok, proxy_ok, sys_ok = not go_viol, not proxy_viol, not sys_viol
if as_json:
    print(json.dumps({
        "audit_dir": audit_dir, "counts": counts,
        "go_units_pg_isolation": {"checked": go_checked, "ok": go_ok, "violations": go_viol},
        "proxy_topology": {"dead_proxy_literal": DEAD_PROXY, "ok": proxy_ok, "violations": proxy_viol, "records": proxy_recs},
        "backup_units": grp["backup"], "core_daemon_units": grp["core"],
        "staged_path_units": {"total": len(path_recs), "ok": path_ok, "path_exists_violations": path_viol, "units": path_recs},
        "system_units_audit": {"checked": sys_checked, "total": len(sys_units), "ok": sys_ok, "violations": sys_viol, "units": sys_units},
        "units": units_out,
    }, indent=2))
else:
    ov = lambda b: "ok" if b else "violation"
    print(f"credential-health: keep migration audit ({audit_dir}):")
    for l in human: print(f"  {l}")
    print(f"summary: total={counts['total']} keep_managed={counts['keep_managed']} no_secrets={counts['no_secrets']} pending_migration={counts['pending_migration']} go_units_pg_isolation={ov(go_ok)}")
    b, c = grp["backup"], grp["core"]
    print(f"summary_k3: backup_units={b['keep_managed']}/{b['total']}(restart_guard_ready={b['restart_guard_ready']}) staged_path_units={len(path_recs)}({ov(path_ok)}) system_units={len(sys_units)}({ov(sys_ok)})")
    print(f"summary_k4: core_daemon_units={c['keep_managed']}/{c['total']}(restart_guard_ready={c['restart_guard_ready']})")
    print(f"summary_proxy: dead_proxy={DEAD_PROXY} {ov(proxy_ok)} violations={','.join(proxy_viol) or '-'}")
    for l in proxy_human: print(f"  {l}")
sys.exit(0 if (proxy_ok and go_ok and path_ok and sys_ok) else 1)
PY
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
  local loaded dm="" dd="" ld="" legacy_why="" named="" own u ru unit_type down_msg="" fpath k base
  local -a jsel codes row_units=() down_reasons=()

  if [ ! -f "$file" ] || [ ! -s "$file" ] || [ "$(stat -c %a "$file" 2>/dev/null)" != 600 ]; then
    up=$(uptime_s)
    if [ "$up" -gt "$grace" ]; then
      fault "$id" delivery_missing "$file absent, empty or not mode 600; host up ${up}s (grace ${grace}s)"
    else
      say "$file not delivered yet; host up ${up}s, within the boot grace (${grace}s)"; in_grace=1
    fi
  fi

  if [ "$unit" != - ]; then
    IFS=',' read -r -a row_units <<<"$unit"
    code=200; [ "$health_url" = - ] || code=$(probe_health_url "$health_url")
    for ru in "${row_units[@]}"; do
      own=${unit_text[$ru]-}; [ -n "$own" ] || own=$(systemctl --user cat "$ru" 2>/dev/null)
      unit_type=$(systemctl --user show "$ru" -p Type --value 2>/dev/null)
      [ -n "$unit_type" ] || ! grep -qiE '^[[:space:]]*Type[[:space:]]*=[[:space:]]*oneshot([[:space:]]|$)' <<<"$own" || unit_type=oneshot
      active=$(systemctl --user is-active "$ru" 2>/dev/null)
      failed_state=$(systemctl --user is-failed "$ru" 2>/dev/null)
      if [ "$unit_type" = oneshot ]; then
        if [ "$active" = failed ] || [ "$failed_state" = failed ]; then down_reasons+=("$ru is ${active:-failed}"); fi
      elif [ "$active" != active ]; then down_reasons+=("$ru is ${active:-unknown}")
      fi

      if [ "$active" = active ] && [ -s "$file" ]; then
        loaded="$cred_root/$ru/$id"
        [ ! -L "$loaded" ] && [ -f "$loaded" ] && [ -r "$loaded" ] || loaded=""
        dm="" dd="" ld=""
        if [ -n "$loaded" ]; then
          dd=$(sha256_hex "$file"); ld=$(sha256_hex "$loaded")
          if [ -n "$dd" ] && [ -n "$ld" ] && [ "$dd" != "$ld" ]; then
            dm=1
            fault "$id" not_loaded "delivered credential digest ${dd:0:16} differs from the $ru loaded credential digest ${ld:0:16}: the running unit holds a pre-rotation key; the spawn-jev-relay.path reload chain restarts it on Keep writes"
          fi
        fi
        if [ -z "$dm" ] && { [ -z "$loaded" ] || [ -z "$dd" ] || [ -z "$ld" ]; }; then
          started=$(systemctl --user show "$ru" -p ExecMainStartTimestamp --value 2>/dev/null)
          started_s=$(LC_ALL=C date -d "$started" +%s 2>/dev/null || echo 0)
          delivered_s=$(stat -c %Y "$file" 2>/dev/null || echo 0)
          [ "$started_s" -gt 0 ] && [ $((delivered_s - started_s)) -gt 60 ] &&
            fault "$id" not_loaded "$file delivered $((delivered_s - started_s))s after $ru started (loaded credential digest unavailable; mtime fallback)"
        fi
      fi

      if [ "$tag" != - ]; then
        inv=$(systemctl --user show "$ru" -p InvocationID --value 2>/dev/null)
        [ -n "$inv" ] && jsel=("_SYSTEMD_INVOCATION_ID=$inv") || jsel=(-u "$ru" -n 400)
        mapfile -t codes < <(journalctl --user "${jsel[@]}" -o cat --no-pager 2>/dev/null | sed -n "s/^$tag: \([0-9][0-9][0-9]\) .*/\1/p" | tail -n 3)
        if [ "${#codes[@]}" -gt 0 ]; then
          newest=${codes[${#codes[@]}-1]}
          case $newest in 401|403) fault "$id" auth_failure "the newest relayed call answered $newest" ;; esac
          [ "${#codes[@]}" -eq 3 ] && ! printf '%s\n' "${codes[@]}" | grep -qx 200 &&
            fault "$id" call_failure "the 3 newest relayed calls answered ${codes[*]}"
        fi
      fi
    done

    if [ "${#down_reasons[@]}" -gt 0 ] || [ "$code" != 200 ]; then
      if [ -n "$in_grace" ]; then
        say "$unit is ${active:-unknown}, waiting for its key within the boot grace"
      else
        if [ "${#down_reasons[@]}" -gt 0 ]; then down_msg=$(IFS='; '; printf '%s' "${down_reasons[*]}")
        elif [ "${#row_units[@]}" -eq 1 ]; then down_msg="${row_units[0]} is ${active:-unknown}"; fi
        [ "$health_url" != - ] && [ "$code" != 200 ] && down_msg="${down_msg:+$down_msg; }$(health_url_label "$health_url") answered ${code:-nothing}"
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
         unit_has_legacy_env_file "$(cat "$fpath" 2>/dev/null)" "$legacy" "$legacy_raw"; then named="${named}${fpath} "; fi
    done
    [ -n "$named" ] && legacy_why=$(add "$legacy_why" "units naming $base: $named")
    for u in "${spawn_units[@]}"; do
      unit_has_legacy_env_file "${unit_text[$u]}" "$legacy" "$legacy_raw" && legacy_why=$(add "$legacy_why" "$u has an EnvironmentFile= naming $base")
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
      own=${unit_text[$ru]-}; [ -n "$own" ] || own=$(systemctl --user cat "$ru" 2>/dev/null)
      if [ -n "$own" ]; then
        grep -qE '^[[:space:]]*EnvironmentFile[[:space:]]*=' <<<"$own" && legacy_why=$(add "$legacy_why" "$ru has an EnvironmentFile=")
        grep -q "^LoadCredential=${id//./\\.}:" <<<"$own" || legacy_why=$(add "$legacy_why" "$ru has no LoadCredential=$id")
      fi
    done
  fi
  [ -n "$legacy_why" ] && fault "$id" legacy_env "$legacy_why"

  if [ "$scanner" != - ] && [ ! -e "$scanner" ] && [ ! -s "$file" ]; then
    if [ -n "$in_grace" ]; then say "the scanner source $scanner and $file are both missing, within the boot grace"
    else fault "$id" scanner_source "the scanner source $scanner and $file are both missing: every value scan refuses"; fi
  fi
  [ -z "$in_grace" ] || return 0
  for c in $cred_classes; do [ -z "${why[$id|$c]-}" ] || return 0; done
  if [ "$unit" = - ]; then say "ok: $id delivered, no legacy env"
  elif [ "$health_url" = - ]; then say "ok: $id delivered, loaded by $unit, no legacy env"
  else say "ok: $id delivered, loaded by $unit, healthz 200, no legacy env"; fi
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

subjects=(); for row in "${rows[@]}"; do subjects+=("${row%%"$row_sep"*}"); done
host_classes="" check_go_units=""
go_units=(spawn-node-edge.service spawn-node-gw.service spawn-node-out.service)

if [ -n "$deploy_units" ]; then
  if [ -d "$deploy_units" ]; then
    drift=""
    for src in "$deploy_units"/spawn-*; do
      [ -f "$src" ] && [ -f "$unit_dir/${src##*/}" ] || continue
      cmp -s -- "$src" "$unit_dir/${src##*/}" || drift="$drift ${src##*/}"
    done
    if [ -z "$drift" ]; then say "ok: installed spawn-* units match $deploy_units"
    else fault "$host_subject" unit_drift "installed units differing from $deploy_units:$drift"; fi
    host_classes=unit_drift check_go_units=1
  else
    say "no folder $deploy_units (CH_DEPLOY_SYSTEMD_DIR): unit drift not checked"
  fi
fi

if [ -z "$check_go_units" ]; then
  for gu in "${go_units[@]}"; do
    if [ -f "$unit_dir/$gu" ] || [ -n "${unit_text[$gu]-}" ]; then check_go_units=1; break; fi
    for drop in "$unit_dir/${gu}.d"/*.conf; do [ -f "$drop" ] && { check_go_units=1; break 2; }; done
  done
fi

if [ -n "$check_go_units" ]; then
  pg_leaks=""
  note_pg_leak() { case " $pg_leaks " in *" $1 "*) ;; *) pg_leaks="$pg_leaks $1" ;; esac; }
  for gu in "${go_units[@]}"; do
    [ -n "$deploy_units" ] && [ -f "$deploy_units/$gu" ] && grep -qiE 'spawn\.env|DATABASE_URL' "$deploy_units/$gu" && note_pg_leak "deploy/$gu"
    [ -f "$unit_dir/$gu" ] && grep -qiE 'spawn\.env|DATABASE_URL' "$unit_dir/$gu" && note_pg_leak "installed/$gu"
    for drop in "$unit_dir/${gu}.d"/*.conf; do [ -f "$drop" ] && grep -qiE 'spawn\.env|DATABASE_URL' "$drop" && note_pg_leak "dropin/$gu/${drop##*/}"; done
    [ -n "${unit_text[$gu]-}" ] && grep -qiE 'spawn\.env|DATABASE_URL' <<<"${unit_text[$gu]}" && note_pg_leak "unit/$gu"
  done
  if [ -z "$pg_leaks" ]; then say "ok: Go front units (spawn-node-{edge,gw,out}) contain zero spawn.env or DATABASE_URL"
  else fault "$host_subject" go_unit_pg_isolation "Go front units referencing spawn.env or DATABASE_URL:$pg_leaks"; fi
  host_classes=${host_classes:+$host_classes }go_unit_pg_isolation
fi

k2b_present=0 k2b_bad=""
for kf in orb.spawn.env gcp-edge.spawn.env spawn.r2.env orb.spawn.r2-store.env spawn.backup.key.k1 spawn.backup.key.k2; do
  kpath="$keep_dir/$kf"
  if [ -e "$kpath" ] || [ -L "$kpath" ]; then
    k2b_present=1
    if [ -L "$kpath" ] || [ ! -f "$kpath" ] || [ ! -s "$kpath" ] || [ "$(stat -c %a "$kpath" 2>/dev/null)" != 600 ]; then
      k2b_bad="${k2b_bad:+$k2b_bad }$kf"
    fi
  fi
done
if [ "$k2b_present" -eq 1 ]; then
  if [ -z "$k2b_bad" ]; then say "ok: Keep K2b static files in $keep_dir are regular non-empty mode 0600"
  else fault "$host_subject" keep_k2b_static "Keep K2b static files in $keep_dir not regular/non-empty/mode 0600: $k2b_bad"; fi
  host_classes=${host_classes:+$host_classes }keep_k2b_static
fi

[ -z "$host_classes" ] || subjects+=("$host_subject")
classes_of() { [ "$1" = "$host_subject" ] && echo "$host_classes" || echo "$cred_classes"; }
for s in "${subjects[@]}"; do
  for c in $(classes_of "$s"); do [ -n "${why[$s|$c]-}" ] && say "FAULT $c: $s: ${why[$s|$c]}"; done
done

db_ready=""
db_open() {
  [ -n "${CH_FAKE_ALERTS-}" ] && return 0
  [ -z "$db_ready" ] || return 0
  if [ -z "${SPAWN_DATABASE_URL-}" ] || [ ! -f "$controller/scripts/pg-url.sh" ]; then
    say "no SPAWN_DATABASE_URL: no alert raised or cleared"; return 1
  fi
  # shellcheck disable=SC1091
  . "$controller/scripts/pg-url.sh"
  pg_url_export "$SPAWN_DATABASE_URL" || { say "SPAWN_DATABASE_URL is not one postgres URL: no alert raised or cleared"; return 1; }
  PGDATABASE=${pg_url_database-}; export PGDATABASE; unset SPAWN_DATABASE_URL; db_ready=1
}
alert_record() {
  [ -n "${CH_FAKE_ALERTS-}" ] && { printf 'RECORD %s\n' "$1" >>"$CH_FAKE_ALERTS"; return 0; }
  psql -X -At -q -v ON_ERROR_STOP=1 -v r="$1" -c "select spawn_alert_record(:'r'::jsonb);"
}
open_alerts() {
  [ -n "${CH_FAKE_ALERTS-}" ] && { sed -n 's/^OPEN //p' "$CH_FAKE_ALERTS" 2>/dev/null; return 0; }
  psql -X -At -q -v ON_ERROR_STOP=1 -v s="$1" -v k="$kind" \
    -c "select key from spawn_alerts where kind = :'k' and subject = :'s' and state = 'open' order by key;"
}

db_open || exit 0
for subject in "${subjects[@]}"; do
  open=$(open_alerts "$subject") || { say "the alerts of $subject could not be read: none raised or cleared"; continue; }
  for c in $(classes_of "$subject"); do
    prefix="$kind:$subject:$c:"
    mine=$(while IFS= read -r k; do [[ $k == "$prefix"* && ${k#"$prefix"} =~ ^[0-9]+$ ]] && printf '%s\n' "$k"; done <<<"$open")
    if [ -n "${why[$subject|$c]-}" ]; then
      [ -n "$mine" ] && continue
      key="$prefix$(date +%s)"
      if alert_record "$(jq -cn --arg key "$key" --arg kind "$kind" --arg subject "$subject" --arg c "$c" \
        --arg text "$subject: ${why[$subject|$c]}" \
        '{type:"alert.fired",key:$key,kind:$kind,subject:$subject,evidence:{class:$c},text:$text,notice:false}')" >/dev/null; then
        say "alert fired: $key"
      else say "alert $key could not be recorded"; fi
    else
      while IFS= read -r key; do
        [ -n "$key" ] || continue
        if alert_record "$(jq -cn --arg key "$key" --arg kind "$kind" --arg subject "$subject" --arg c "$c" \
          '{type:"alert.cleared",key:$key,kind:$kind,subject:$subject,evidence:{class:$c}}')" >/dev/null; then
          say "alert cleared: $key"
        else say "alert $key could not be cleared"; fi
      done <<<"$mine"
    fi
  done
done
exit 0
