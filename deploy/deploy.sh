#!/usr/bin/env bash
# Deploy the checked-out commit to the live fleet on this host.
# usage: deploy/deploy.sh <verdict-file> | --landed <outcome-file> | --main | --check-phase2-cutover [<dir>]
# SPAWN_DEPLOY_EDGE_MODE=legacy (default) | go-uds (Phase 2 split UDS+Go fronts).
set -euo pipefail

PROG=deploy
live=${SPAWN_LIVE:-$HOME/.local/share/spawn-rsi}
missions=$live/missions/spawn.git
pending=$live/deploy.pending
target=${SPAWN_DEPLOY_TARGET:-${XDG_CACHE_HOME:-$HOME/.cache}/spawn/deploy-target}
min_free_gb=${SPAWN_DEPLOY_MIN_FREE_GB:-10}
drain_secs=${SPAWN_DEPLOY_DRAIN_SECS:-3600}
mirror_secs=${SPAWN_DEPLOY_MIRROR_SECS:-60}
edge_mode_env=${SPAWN_DEPLOY_EDGE_MODE+set}
edge_mode=${SPAWN_DEPLOY_EDGE_MODE:-legacy}
core_sock_timeout_secs=${SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS:-15}
repo=$(git rev-parse --show-toplevel)
cd "$repo"
# shellcheck source=deploy/backup/lib.sh
. "$repo/deploy/backup/lib.sh"
# shellcheck source=scripts/sandbox.sh
. "$repo/scripts/sandbox.sh"
# shellcheck source=deploy/detach.sh
. "$repo/deploy/detach.sh"

say() { printf 'deploy: %s\n' "$*"; }
rm_tree() {
  python3 -I -c 'import os, shutil, sys
for p in sys.argv[1:]:
    if os.path.isdir(p) and not os.path.islink(p): shutil.rmtree(p, ignore_errors=True)
    elif os.path.lexists(p):
        try: os.unlink(p)
        except OSError: pass' "$@" 2>/dev/null || true
}

validate_edge_mode() {
  case $edge_mode in
  legacy | go-uds) ;;
  *)
    die "SPAWN_DEPLOY_EDGE_MODE must be 'legacy' or 'go-uds', not '$edge_mode'; nothing was done, \
and an owner's hold on $missions stays held (deploy again, or: spawn mission release --source $missions)"
    ;;
  esac
  [[ $core_sock_timeout_secs =~ ^[1-9][0-9]*$ ]] && [ "${#core_sock_timeout_secs}" -le 3 ] && [ "$core_sock_timeout_secs" -le 300 ] ||
    die "SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS must be a whole number of seconds from 1 to 300, not '$core_sock_timeout_secs'"
}
node_edge_env_path() { printf '%s' "${SPAWN_NODE_EDGE_ENV:-$HOME/.config/spawn/node-edge.env}"; }
file_mode_octal() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1" 2>/dev/null || true; }
nearest_existing_path() {
  local dir=$1
  while [ ! -e "$dir" ] && [ "$dir" != / ] && [ "$dir" != . ]; do dir=$(dirname "$dir"); done
  printf '%s' "$dir"
}

read_env_var_from_file() { # <file> <key> <out_var>
  local file=$1 key=$2 out_var=$3 val="" line="" found=0
  if [ -f "$file" ] && [ -r "$file" ]; then
    while IFS= read -r line || [ -n "$line" ]; do
      line=${line%$'\r'}
      line=${line#"${line%%[![:space:]]*}"}
      case $line in
      "" | \#*) continue ;;
      export[[:space:]]*)
        line=${line#export}
        line=${line#"${line%%[![:space:]]*}"}
        ;;
      esac
      case $line in
      "${key}="*)
        val=${line#*=}
        if [ "${#val}" -ge 2 ]; then
          case $val in
          \"*\") val=${val#\"}; val=${val%\"} ;;
          \'*\') val=${val#\'}; val=${val%\'} ;;
          esac
        fi
        found=1
        ;;
      esac
    done <"$file"
  fi
  if [ "$found" -eq 1 ]; then printf -v "$out_var" '%s' "$val"; else printf -v "$out_var" '%s' ""; fi
}
valid_serve_token() { local tok=$1 LC_ALL=C; [ -n "$tok" ] && [[ $tok =~ ^[!-~]+$ ]]; }
format_serve_token_line() { # <token> <out_var>
  local tok=$1 out_var=$2 escaped=""
  case $tok in
  *\'* | *\"* | *\\* | *\#*)
    if [[ $tok != *\'* ]]; then
      printf -v "$out_var" "SPAWN_SERVE_TOKEN='%s'" "$tok"
    else
      escaped=${tok//\\/\\\\}
      escaped=${escaped//\"/\\\"}
      printf -v "$out_var" 'SPAWN_SERVE_TOKEN="%s"' "$escaped"
    fi
    ;;
  *) printf -v "$out_var" 'SPAWN_SERVE_TOKEN=%s' "$tok" ;;
  esac
}
precheck_fail() { printf 'deploy: precheck failed: %s\n' "$*" >&2; }
check_node_edge_env_clean() { # <edge_env> <prefix>
  local edge_env=$1 prefix=$2
  if [ -L "$edge_env" ]; then printf '%s %s must be a regular file, not a symlink\n' "$prefix" "$edge_env" >&2; return 1; fi
  if [ -e "$edge_env" ] && [ ! -f "$edge_env" ]; then printf '%s %s must be a regular file\n' "$prefix" "$edge_env" >&2; return 1; fi
  if [ -f "$edge_env" ]; then
    [ -r "$edge_env" ] || { printf '%s %s is not readable\n' "$prefix" "$edge_env" >&2; return 1; }
    if grep -qiE 'DATABASE_URL|spawn\.env' "$edge_env"; then
      printf '%s %s references DATABASE_URL or spawn.env (zero-DB boundary violated; contents not printed)\n' "$prefix" "$edge_env" >&2
      return 1
    fi
  fi
}

check_phase2_edge_auth() {
  local spawn_env=$live/spawn.env edge_env edge_dir parent spawn_tok="" edge_tok=""
  edge_env=$(node_edge_env_path) edge_dir=$(dirname "$edge_env")
  check_node_edge_env_clean "$edge_env" "deploy: precheck failed:" || return 1
  if [ -e "$spawn_env" ] && [ ! -r "$spawn_env" ]; then precheck_fail "$spawn_env is not readable"; return 1; fi
  read_env_var_from_file "$spawn_env" SPAWN_SERVE_TOKEN spawn_tok
  if [ -n "$spawn_tok" ]; then
    valid_serve_token "$spawn_tok" || { precheck_fail "SPAWN_SERVE_TOKEN in $spawn_env contains invalid whitespace or control characters (not printed)"; return 1; }
    if [ -f "$edge_env" ]; then
      read_env_var_from_file "$edge_env" SPAWN_SERVE_TOKEN edge_tok
      if [ "$edge_tok" != "$spawn_tok" ] || [ "$(file_mode_octal "$edge_env")" != "600" ]; then
        [ -w "$edge_dir" ] && [ -w "$edge_env" ] || { precheck_fail "cannot sync SPAWN_SERVE_TOKEN into $edge_env (not writable)"; return 1; }
        say "phase2 cutover precheck note: SPAWN_SERVE_TOKEN in $spawn_env will be synced into $edge_env (mode 0600) on go-uds deploy"
      fi
    else
      if [ -L "$edge_dir" ] && [ ! -d "$edge_dir" ]; then precheck_fail "$edge_dir is a broken symlink"; return 1; fi
      if [ -e "$edge_dir" ]; then
        [ -d "$edge_dir" ] && [ -w "$edge_dir" ] || { precheck_fail "cannot create $edge_env ($edge_dir not writable directory)"; return 1; }
      else
        parent=$(nearest_existing_path "$edge_dir")
        [ -d "$parent" ] && [ -w "$parent" ] || { precheck_fail "cannot create $edge_env (parent $parent not writable)"; return 1; }
      fi
      say "phase2 cutover precheck note: $edge_env is absent; SPAWN_SERVE_TOKEN from $spawn_env will be provisioned into $edge_env (mode 0600) on go-uds deploy"
    fi
  elif [ -f "$edge_env" ]; then
    read_env_var_from_file "$edge_env" SPAWN_SERVE_TOKEN edge_tok
    if [ -n "$edge_tok" ] && ! valid_serve_token "$edge_tok"; then
      precheck_fail "SPAWN_SERVE_TOKEN in $edge_env contains invalid whitespace or control characters (not printed)"
      return 1
    fi
  fi
}

sync_node_edge_env() {
  local spawn_env=$live/spawn.env edge_env edge_dir spawn_tok="" token_line="" mode="" rc=0
  edge_env=$(node_edge_env_path) edge_dir=$(dirname "$edge_env")
  check_node_edge_env_clean "$edge_env" "deploy: error:" ||
    die "phase2 edge auth refused: $edge_env failed safety check (zero-DB boundary / regular file required)"
  [ ! -e "$spawn_env" ] || [ -r "$spawn_env" ] || die "phase2 edge auth refused: $spawn_env is not readable"
  read_env_var_from_file "$spawn_env" SPAWN_SERVE_TOKEN spawn_tok
  [ -n "$spawn_tok" ] || return 0
  valid_serve_token "$spawn_tok" ||
    die "phase2 edge auth refused: SPAWN_SERVE_TOKEN in $spawn_env contains invalid whitespace or control characters (not printed)"
  format_serve_token_line "$spawn_tok" token_line
  (
    set -euo pipefail
    umask 077
    mkdir -p "$edge_dir"
    tmp=$(mktemp "$edge_dir/.node-edge.env.XXXXXX")
    trap 'rm -f "$tmp"' EXIT
    if [ -f "$edge_env" ]; then
      while IFS= read -r line || [ -n "$line" ]; do
        line=${line%$'\r'}
        [[ $line =~ ^[[:space:]]*(export[[:space:]]+)?SPAWN_SERVE_TOKEN= ]] && continue
        printf '%s\n' "$line" >>"$tmp"
      done <"$edge_env"
    fi
    printf '%s\n' "$token_line" >>"$tmp"
    chmod 0600 "$tmp"
    grep -qiE 'DATABASE_URL|spawn\.env' "$tmp" && exit 1
    if [ -f "$edge_env" ] && cmp -s "$tmp" "$edge_env"; then rm -f "$tmp"; chmod 0600 "$edge_env"; exit 0; fi
    mv -f "$tmp" "$edge_env"
    chmod 0600 "$edge_env"
    exit 10
  ) || rc=$?
  case $rc in 0 | 10) ;; *) die "phase2 edge auth refused: failed to sync SPAWN_SERVE_TOKEN into $edge_env cleanly" ;; esac
  mode=$(file_mode_octal "$edge_env")
  if [ ! -f "$edge_env" ] || [ -L "$edge_env" ] || grep -qiE 'DATABASE_URL|spawn\.env' "$edge_env" || [ "$mode" != "600" ]; then
    die "phase2 edge auth failed post-sync verification for $edge_env (mode ${mode:-unknown})"
  fi
  if [ "$rc" -eq 10 ]; then say "phase2 edge auth: synced SPAWN_SERVE_TOKEN into $edge_env (mode 0600)"
  else say "phase2 edge auth: $edge_env already in sync (mode 0600)"
  fi
}

check_phase2_cutover() { # [<units-dir>]
  local units_dir=${1:-${SPAWN_DEPLOY_UNITS_DIR:-$repo/deploy/systemd}}
  local unit_dir=${SPAWN_UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}
  local node_bin=${SPAWN_NODE_BIN:-$live/bin/spawn-node} bad=0 u conf
  if [ ! -f "$node_bin" ] || [ ! -x "$node_bin" ]; then precheck_fail "missing executable spawn-node binary at $node_bin"; bad=1; fi
  [ -d "$units_dir" ] || { precheck_fail "missing systemd units directory $units_dir"; return 1; }
  for u in spawn-core.service spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
    if [ ! -f "$units_dir/$u" ] || [ -L "$units_dir/$u" ]; then precheck_fail "missing regular Phase 2 unit file $units_dir/$u"; bad=1; fi
  done
  for u in spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
    if [ -f "$units_dir/$u" ] && grep -qiE 'spawn\.env|DATABASE_URL' "$units_dir/$u"; then
      precheck_fail "Go front unit $units_dir/$u references spawn.env or DATABASE_URL"; bad=1
    fi
    shopt -s nullglob
    for conf in "$unit_dir/${u}.d"/*.conf; do
      if [ -f "$conf" ] && grep -qiE 'spawn\.env|DATABASE_URL' "$conf"; then
        precheck_fail "drop-in $conf references spawn.env or DATABASE_URL"; bad=1
      fi
    done
    shopt -u nullglob
  done
  if [ -f "$units_dir/spawn-node-out.service" ]; then
    if ! grep -qE '^[[:space:]]*LoadCredential=typesafe\.api-key:/run/keep/typesafe\.api-key[[:space:]]*$' "$units_dir/spawn-node-out.service"; then
      precheck_fail "$units_dir/spawn-node-out.service missing LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key"; bad=1
    fi
    if ! grep -qE '^[[:space:]]*RestartPreventExitStatus=243[[:space:]]+78[[:space:]]*$' "$units_dir/spawn-node-out.service"; then
      precheck_fail "$units_dir/spawn-node-out.service missing RestartPreventExitStatus=243 78"; bad=1
    fi
  fi
  check_phase2_edge_auth || bad=1
  [ "$bad" -eq 0 ] || return 1
  say "phase2 cutover precheck ok (spawn-node: $node_bin; units: $units_dir)"
}

# Resolve systemd v257 [Service] Environment=/EnvironmentFile= for <unit> without sourcing or printing secrets.
read_unit_env_setting() { # <unit> <env-file> <key> <default> <out-var>
  local udir=${SPAWN_UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}
  local rdir=${XDG_RUNTIME_DIR:-/run/user/$(id -u)} val
  val=$(python3 -I - "$udir" "$1" "$2" "$3" "$4" "$HOME" "$rdir" <<'PY'
import glob, os, re, sys
udir, unit, fallback, key, default, home, rdir = sys.argv[1:]
ESC = {'a': b'\a', 'b': b'\b', 'f': b'\f', 'n': b'\n', 'r': b'\r', 't': b'\t', 'v': b'\v',
       '\\': b'\\', '"': b'"', "'": b"'", 's': b' '}
def valid_cp(cp):
    return cp < 0x110000 and (cp & 0xFFFFF800) != 0xD800 and not (0xFDD0 <= cp <= 0xFDEF) and (cp & 0xFFFE) != 0xFFFE
def cunescape(b, i):
    if i >= len(b): return None, i
    c = chr(b[i])
    if c in ESC: return ESC[c], i + 1
    if c == 'x' and i + 3 <= len(b) and re.fullmatch(rb'[0-9A-Fa-f]{2}', b[i+1:i+3]):
        v = int(b[i+1:i+3], 16)
        return (bytes([v]), i + 3) if v else (None, i)
    if '0' <= c <= '7' and i + 3 <= len(b) and re.fullmatch(rb'[0-7]{3}', b[i:i+3]):
        v = int(b[i:i+3], 8)
        return (bytes([v]), i + 3) if 0 < v <= 255 else (None, i)
    if c in ('u', 'U'):
        n = 4 if c == 'u' else 8
        if i + 1 + n <= len(b) and re.fullmatch(rb'[0-9A-Fa-f]{' + str(n).encode() + rb'}', b[i+1:i+1+n]):
            v = int(b[i+1:i+1+n], 16)
            if v and (c == 'u' or valid_cp(v)):
                return chr(v).encode('utf-8', 'surrogatepass'), i + 1 + n
    return None, i
def split_words(raw):
    out, cur, in_w, q, i = [], bytearray(), False, None, 0
    while i < len(raw):
        ch = raw[i:i+1]; i += 1
        if ch == b'\\':
            dec, i = cunescape(raw, i)
            if dec is None: in_w, q = False, None; break
            cur.extend(dec); in_w = True
        elif q is not None:
            if ch == q: q = None
            else: cur.extend(ch)
        elif ch in (b' ', b'\t', b'\n', b'\r'):
            if in_w: out.append(bytes(cur)); cur.clear(); in_w = False
        elif ch in (b'"', b"'"):
            q, in_w = ch, True
        else:
            cur.extend(ch); in_w = True
    if q is None and in_w: out.append(bytes(cur))
    return out
def utf8_ok(b):
    try: s = b.decode('utf-8')
    except UnicodeDecodeError: return False
    return all(valid_cp(ord(ch)) for ch in s)
def logical_lines(path):
    lines, cont, open_c, bom = [], b'', False, False
    with open(path, 'rb') as f:
        for raw in f.read().split(b'\n'):
            if raw.endswith(b'\r'): raw = raw[:-1]
            lead = raw.lstrip(b' \t\n\r')
            if lead.startswith((b'#', b';')): continue
            if not bom and raw.startswith(b'\xef\xbb\xbf'): raw, bom = raw[3:], True
            raw = cont + raw
            bs = len(raw) - len(raw.rstrip(b'\\'))
            if bs % 2 == 1: cont, open_c = raw[:-1] + b' ', True; continue
            lines.append(raw); cont, open_c = b'', False
    if open_c: lines.append(cont)
    return lines
def env_file_path(raw):
    try: s = raw.decode('utf-8')
    except UnicodeDecodeError: return None
    out, i = [], 0
    while i < len(s):
        if s[i] != '%': out.append(s[i]); i += 1; continue
        if i + 1 >= len(s): return None
        spec = s[i+1]; i += 2
        if spec == '%': out.append('%')
        elif spec == 'h': out.append(home)
        elif spec == 't': out.append(rdir)
        else: return None
    p = ''.join(out)
    if p.startswith('-'): p = p[1:]
    if not p.startswith('/') or '/../' in f'/{p}/': return None
    return p
sources, env_files = [], []
unit_path = os.path.join(udir, unit)
if os.path.isfile(unit_path): sources.append(unit_path)
elif fallback: env_files.append(fallback)
sources.extend(sorted(p for p in glob.glob(os.path.join(udir, unit + '.d', '*.conf')) if os.path.isfile(p)))
val, key_b = default, key.encode('utf-8') + b'='
for src in sources:
    try: lines = logical_lines(src)
    except OSError: continue
    sec = b''
    for ln in lines:
        ln = ln.strip()
        if ln.startswith(b'[') and ln.endswith(b']'): sec = ln; continue
        if sec != b'[Service]' or b'=' not in ln: continue
        k, v = ln.split(b'=', 1)
        k, v = k.strip(), v.lstrip()
        if k == b'Environment':
            if not v: val = default; continue
            for w in split_words(v):
                if w.startswith(key_b) and utf8_ok(w):
                    rhs = w[len(key_b):].decode('utf-8')
                    val = rhs if rhs else default
        elif k == b'EnvironmentFile':
            if not v: env_files.clear(); continue
            p = env_file_path(v)
            if p: env_files.append(p)
for ef in env_files:
    if not (os.path.isfile(ef) and os.access(ef, os.R_OK)): continue
    found = None
    with open(ef, 'r', encoding='utf-8', errors='replace') as f:
        for ln in f:
            ln = ln.rstrip('\r\n').lstrip()
            if not ln or ln.startswith('#'): continue
            if re.match(r'^export\s+', ln): ln = re.sub(r'^export\s+', '', ln)
            if ln.startswith(key + '='):
                v = ln[len(key) + 1:]
                if len(v) >= 2 and v[0] == v[-1] and v[0] in ('"', "'"): v = v[1:-1]
                found = v
    if found: val = found
sys.stdout.write(val)
PY
  ) || val=$4
  printf -v "$5" '%s' "$val"
}

loopback_http_url() { # <address> <path>
  python3 -I - "$1" "$2" <<'PY'
import ipaddress, sys
addr, path = sys.argv[1], sys.argv[2]
if addr.startswith("0.0.0.0:"):
    addr = "127.0.0.1:" + addr[8:]
elif addr.startswith("[") and "]:" in addr:
    host, port = addr[1:].split("]:", 1)
    try:
        if ipaddress.IPv6Address(host).is_unspecified:
            addr = f"[::1]:{port}"
    except ValueError:
        pass
elif addr.startswith(":"):
    addr = "127.0.0.1" + addr
elif addr.isdigit():
    addr = "127.0.0.1:" + addr
print(f"http://{addr}{path}")
PY
}
http_front_answers() {
  local code
  code=$(curl --disable --noproxy '*' --silent --output /dev/null --write-out '%{http_code}' --max-time "$2" "$1") || true
  if [ -n "${3-}" ]; then [ "$code" = "$3" ]; else [[ $code =~ ^[1-5][0-9][0-9]$ ]]; fi
}
uds_front_answers() {
  [ -S "$1" ] && [ ! -L "$1" ] &&
    curl --disable --noproxy '*' --silent --fail --max-time "$3" --unix-socket "$1" -o /dev/null "http://localhost$2"
}
unit_runtime_state() {
  local out line load="" active="" sub="" pid=""
  out=$(systemctl --user show --property=LoadState --property=ActiveState --property=SubState --property=MainPID "$1") || return 1
  while IFS= read -r line; do
    case $line in
    LoadState=*) load=${line#*=} ;;
    ActiveState=*) active=${line#*=} ;;
    SubState=*) sub=${line#*=} ;;
    MainPID=*) pid=${line#*=} ;;
    esac
  done <<<"$out"
  printf '%s %s %s %s\n' "${load:-not-found}" "${active:-inactive}" "${sub:-dead}" "${pid:-0}"
}

pid_listens_tcp() { # <pid> <address>
  python3 -I - "$1" "$2" <<'PY'
import ipaddress, os, struct, sys
pid, addr = int(sys.argv[1]), sys.argv[2]
def to_proc(ip):
    b = ip.packed
    return "".join(f"{struct.unpack('=I', b[i:i+4])[0]:08X}" for i in range(0, len(b), 4))
bracketed = False
if addr.startswith("[") and "]:" in addr:
    host, port_s = addr[1:].split("]:", 1); bracketed = True
elif ":" in addr:
    host, port_s = addr.rsplit(":", 1)
    if any(c in host for c in ":[]"): sys.exit(1)
else:
    host, port_s = "", addr
if not port_s.isdigit() or not (1 <= int(port_s) <= 65535): sys.exit(1)
ph = f"{int(port_s):04X}"
v6any = "0" * 32
v6lo = to_proc(ipaddress.IPv6Address("::1"))
v4lo = to_proc(ipaddress.IPv4Address("127.0.0.1"))
try:
    if bracketed:
        ip6 = ipaddress.IPv6Address(host)
        keys = {f"{to_proc(ip6)}:{ph}"}
        if ip6.ipv4_mapped: keys.add(f"{to_proc(ip6.ipv4_mapped)}:{ph}")
    elif host == "0.0.0.0":
        keys = {f"00000000:{ph}", f"{v6any}:{ph}"}
    elif host == "":
        keys = {f"00000000:{ph}", f"{v6any}:{ph}", f"{v4lo}:{ph}"}
    elif host == "localhost":
        keys = {f"{v4lo}:{ph}", f"{v6lo}:{ph}"}
    else:
        keys = {f"{to_proc(ipaddress.IPv4Address(host))}:{ph}"}
except ValueError:
    sys.exit(1)
inodes = set()
try:
    for name in os.listdir(f"/proc/{pid}/fd"):
        try: link = os.readlink(f"/proc/{pid}/fd/{name}")
        except OSError: continue
        if link.startswith("socket:[") and link.endswith("]"): inodes.add(link[8:-1])
except OSError:
    sys.exit(1)
if not inodes: sys.exit(1)
for path in ("/proc/net/tcp", "/proc/net/tcp6"):
    if not os.access(path, os.R_OK):
        if path == "/proc/net/tcp": sys.exit(1)
        continue
    with open(path) as f:
        next(f, None)
        for line in f:
            cols = line.split()
            if len(cols) >= 10 and cols[3] == "0A" and cols[1] in keys and cols[9] in inodes:
                sys.exit(0)
sys.exit(1)
PY
}

pid_listens_uds() {
  [ -S "$2" ] && [ ! -L "$2" ] && command -v python3 >/dev/null 2>&1 || return 1
  uds_owner_diag "$1" "$2"
}
uds_owner_diag() {
  python3 -I - "$1" "$2" <<'PY'
import errno, os, re, socket, stat, struct, sys
UNAVAILABLE = {errno.EPROTONOSUPPORT, errno.EPERM, errno.ENOENT, errno.EAFNOSUPPORT, errno.EACCES, errno.EOPNOTSUPP}
def kdev(maj, mn): return (maj << 20) | mn
def held_sockets(pid):
    held = set()
    for name in os.listdir(f"/proc/{pid}/fd"):
        try: link = os.readlink(f"/proc/{pid}/fd/{name}")
        except OSError: continue
        if link.startswith("socket:[") and link.endswith("]"): held.add(int(link[8:-1]))
    return held
def mount_dev(path):
    real, best, best_len = os.path.realpath(os.path.dirname(path) or "."), None, -1
    with open("/proc/self/mountinfo") as f:
        for line in f:
            fields = line.split()
            pt = re.sub(r"\\([0-7]{3})", lambda m: chr(int(m.group(1), 8)), fields[4])
            if (real == pt or real.startswith(pt.rstrip("/") + "/")) and len(pt) >= best_len:
                best, best_len = fields[2], len(pt)
    if best is None: return None
    maj, mn = best.split(":")
    return kdev(int(maj), int(mn))
def owned_by_diag(held, ino, devs):
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW | socket.SOCK_CLOEXEC, 4) as s:
        s.settimeout(2)
        req = struct.pack("=BBHIIIII", socket.AF_UNIX, 0, 0, 0xFFFFFFFF, 0, 0x02, 0, 0)
        s.sendto(struct.pack("=IHHII", 16 + len(req), 20, 0x301, 1, 0) + req, (0, 0))
        found = False
        while True:
            data = s.recv(1 << 17)
            if not data: raise ValueError("netlink: no answer")
            off = 0
            while off + 16 <= len(data):
                length, kind = struct.unpack_from("=IH", data, off)
                if length < 16 or off + length > len(data): raise ValueError("netlink: bad message")
                if kind == 3: return found
                if kind == 2:
                    err = -struct.unpack_from("=i", data, off + 16)[0]
                    raise OSError(err, os.strerror(err))
                if kind == 20 and length >= 32:
                    _, utype, ustate, _, uino = struct.unpack_from("=BBBBI", data, off + 16)
                    at = off + 32
                    while at + 4 <= off + length:
                        alen, atype = struct.unpack_from("=HH", data, at)
                        if alen < 4: break
                        if atype == 1 and alen >= 12 and utype == 1 and ustate == 10 and uino in held:
                            vino, vdev = struct.unpack_from("=II", data, at + 4)
                            found = found or (vino == ino & 0xFFFFFFFF and vdev in devs)
                        at += (alen + 3) & ~3
                off += (length + 3) & ~3
def listens_at_all(held):
    with open("/proc/net/unix") as f:
        next(f)
        for line in f:
            x = line.split()
            if len(x) >= 7 and x[4] == "0001" and x[5] == "01" and int(x[3], 16) & 0x10000 and int(x[6]) in held:
                return True
    return False
def peer_pid(path):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM | socket.SOCK_CLOEXEC) as c:
        c.settimeout(1); c.connect(path)
        return struct.unpack("=iII", c.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[0]
def main():
    pid, path = int(sys.argv[1]), sys.argv[2]
    st, held = os.lstat(path), held_sockets(pid)
    if not stat.S_ISSOCK(st.st_mode) or not held: return 1
    devs = {kdev(os.major(st.st_dev), os.minor(st.st_dev))}
    try:
        dev = mount_dev(path)
        if dev is not None: devs.add(dev)
    except (OSError, ValueError, IndexError): pass
    try: return 0 if owned_by_diag(held, st.st_ino, devs) else 1
    except OSError as e:
        if e.errno not in UNAVAILABLE: return 1
    try: return 0 if listens_at_all(held) and peer_pid(path) == pid else 1
    except (OSError, ValueError, StopIteration, struct.error): return 1
try: code = main()
except BaseException: code = 1
sys.exit(code)
PY
}

wait_for_unit_ready() { # <unit> <timeout> <http|uds> <addr|sock> <path> [<code>]
  local unit=$1 timeout_secs=$2 kind=$3 where=$4 path=$5 code=${6-} probe_max=2 deadline left url=""
  local load active sub pid active2 sub2 pid2
  if ! command -v curl >/dev/null 2>&1; then
    printf 'deploy: checking that %s serves needs curl\n' "$unit" >&2
    return 1
  fi
  [ "$kind" = uds ] || url=$(loopback_http_url "$where" "$path")
  deadline=$((SECONDS + timeout_secs))
  while :; do
    read -r load active sub pid <<<"$(unit_runtime_state "$unit")" || return 1
    [ -n "$load" ] || return 1
    case "$load $active" in
    "not-found "* | "masked "* | *" failed" | *" inactive" | *" deactivating")
      printf 'deploy: %s is %s (%s), not serving (systemctl --user status %s)\n' "$unit" "$active" "$load" "$unit" >&2
      return 1
      ;;
    esac
    if [ "$active $sub" = "active running" ] && [[ $pid =~ ^[1-9][0-9]*$ ]] &&
      unit_pid_listens "$kind" "$pid" "$where"; then
      left=$((deadline - SECONDS))
      [ "$left" -le "$probe_max" ] || left=$probe_max
      if [ "$left" -gt 0 ] && front_answers "$kind" "$where" "$path" "$url" "$code" "$left"; then
        read -r _ active2 sub2 pid2 <<<"$(unit_runtime_state "$unit")" || return 1
        if [ "$active2 $sub2 $pid2" = "active running $pid" ] && unit_pid_listens "$kind" "$pid" "$where"; then
          say "$unit serves at $where (main process $pid)"
          return 0
        fi
      fi
    fi
    if [ "$((deadline - SECONDS))" -le 0 ]; then
      printf 'deploy: %s did not serve at %s within %ss (systemctl --user status %s)\n' "$unit" "$where" "$timeout_secs" "$unit" >&2
      return 1
    fi
    sleep 0.2
  done
}
unit_pid_listens() { [ "$1" = http ] && pid_listens_tcp "$2" "$3" || pid_listens_uds "$2" "$3"; }
front_answers() { [ "$1" = http ] && http_front_answers "$4" "$6" "$5" || uds_front_answers "$2" "$3" "$6"; }
wait_for_unit_http_ready() { wait_for_unit_ready "$1" "$4" http "$2" "$3" "${5-}"; }
wait_for_unit_uds_ready() { wait_for_unit_ready "$1" "$4" uds "$2" "$3"; }

unit_state() {
  local load active
  load=$(systemctl --user show --property=LoadState --value "$1") || return 1
  active=$(systemctl --user show --property=ActiveState --value "$1") || return 1
  printf '%s %s\n' "${load:-not-found}" "${active:-inactive}"
}
unit_running() {
  local state
  state=$(unit_state "$1") || return 0
  case $state in *" inactive" | *" failed") return 1 ;; *) return 0 ;; esac
}
stop_together() {
  local unit state units=() absent=() masked=()
  for unit in "$@"; do
    if ! state=$(unit_state "$unit"); then units+=("$unit"); continue; fi
    case $state in
    "not-found inactive" | "not-found failed") absent+=("$unit") ;;
    "masked inactive" | "masked failed") masked+=("$unit") ;;
    *) units+=("$unit") ;;
    esac
  done
  [ "${#absent[@]}" -eq 0 ] || say "not installed, nothing to stop: ${absent[*]}"
  [ "${#masked[@]}" -eq 0 ] || say "masked and not running, nothing to stop: ${masked[*]}"
  [ "${#units[@]}" -gt 0 ] || return 0
  say "stopping ${units[*]}"
  systemctl --user stop "${units[@]}"
}
restart_if_installed() {
  local state
  state=$(unit_state "$1") || return
  case $state in
  "not-found inactive" | "not-found failed") say "$1 is not installed (not restarted)"; return 0 ;;
  "masked "*) say "$1 is masked (not restarted)"; return 0 ;;
  esac
  say "restarting $1"
  systemctl --user restart "$1"
}

phase2_rollback_marker() { printf '%s/phase2-rollback.pending\n' "$live"; }
write_phase2_rollback_marker() {
  local marker
  marker=$(phase2_rollback_marker)
  mkdir -p "$live" || return
  : >"$marker" || return
  say "phase2 rollback pending until the legacy fronts serve again ($marker)"
}

phase2_stopped=0
stop_phase2_units_if_active() {
  local u
  phase2_stopped=0
  [ ! -f "$(phase2_rollback_marker)" ] || phase2_stopped=1
  for u in spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service \
    spawn-node-gw.service spawn-node-out.service spawn-core.socket spawn-core.service; do
    ! unit_running "$u" || phase2_stopped=1
  done
  if [ "$phase2_stopped" = 1 ]; then write_phase2_rollback_marker || return; fi
  stop_together spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service || return
  for u in spawn-node-gw.service spawn-node-out.service; do
    if unit_running "$u"; then
      say "stopping running Phase 2 unit $u before legacy restart"
      systemctl --user stop "$u" || return
    fi
  done
  stop_together spawn-core.socket spawn-core.service || return
}

restart_legacy_front_if_installed() { # <unit> <env_file> <key> <default> <path> [<code>]
  local unit=$1 rc=0 addr=""
  systemctl --user restart "$unit" || rc=$?
  case $rc in
  0)
    say "restarted legacy unit $unit"
    read_unit_env_setting "$unit" "$2" "$3" "$4" addr
    wait_for_unit_http_ready "$unit" "$addr" "$5" "$core_sock_timeout_secs" "${6-}" || return
    ;;
  5) say "legacy unit $unit is not installed (skipped on rollback)" ;;
  *) return "$rc" ;;
  esac
}
restart_legacy_rollback_units() {
  local serve_addr
  read_unit_env_setting spawn-serve.service "$live/spawn.env" SPAWN_SERVE_ADDRESS 127.0.0.1:8787 serve_addr
  wait_for_unit_http_ready spawn-serve.service "$serve_addr" / "$core_sock_timeout_secs" || return
  restart_legacy_front_if_installed spawn-node-gateway.service "$HOME/.config/spawn/node-gateway.env" \
    SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 / || return
  restart_legacy_front_if_installed spawn-jev-relay.service "" JEV_RELAY_ADDRESS 127.0.0.1:8790 /healthz 200 || return
  restart_if_installed spawn-node-gateway.path || return
  restart_if_installed spawn-jev-relay.path || return
}
restart_legacy() {
  stop_phase2_units_if_active || return
  systemctl --user restart spawn-loop spawn-integrate spawn-serve || return
  if [ "$phase2_stopped" = 1 ]; then
    restart_legacy_rollback_units || return
    rm -f "$(phase2_rollback_marker)" || return
  fi
}
restart_go_uds() {
  local runtime_dir core_sock out_sock edge_addr gw_addr
  sync_node_edge_env || return
  runtime_dir=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
  core_sock=${SPAWN_CORE_SOCK:-$runtime_dir/spawn/core.sock}
  out_sock=$runtime_dir/spawn/out.sock
  say "phase2 cutover: starting spawn-core.service and waiting for it to answer on $core_sock (timeout ${core_sock_timeout_secs}s)"
  systemctl --user restart spawn-core.service || return
  if ! wait_for_unit_uds_ready spawn-core.service "$core_sock" /ipc/v1/hello "$core_sock_timeout_secs"; then
    if [ "${stopped-0}" = 1 ]; then
      systemctl --user restart spawn-loop spawn-integrate ||
        printf 'deploy: warning: could not restart spawn-loop/spawn-integrate after core.sock timeout\n' >&2
      stopped=0
    fi
    die "phase2 cutover aborted: spawn-core did not answer on core.sock ($core_sock) within ${core_sock_timeout_secs}s; legacy units were left untouched"
  fi
  write_phase2_rollback_marker || return
  stop_together spawn-serve.socket spawn-serve.service || return
  stop_together spawn-node-gateway.path spawn-node-gateway.socket spawn-node-gateway.service || return
  stop_together spawn-jev-relay.path spawn-jev-relay.service || return
  systemctl --user restart spawn-node-edge.service spawn-node-gw.service spawn-node-out.service || return
  restart_if_installed spawn-node-edge.path || return
  systemctl --user restart spawn-loop spawn-integrate || return
  read_unit_env_setting spawn-node-edge.service "$(node_edge_env_path)" SPAWN_SERVE_ADDRESS 127.0.0.1:8787 edge_addr
  read_unit_env_setting spawn-node-gw.service "$HOME/.config/spawn/node-gw.env" SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 gw_addr
  wait_for_unit_uds_ready spawn-core.service "$core_sock" /ipc/v1/hello "$core_sock_timeout_secs" || return
  wait_for_unit_http_ready spawn-node-edge.service "$edge_addr" / "$core_sock_timeout_secs" || return
  wait_for_unit_http_ready spawn-node-gw.service "$gw_addr" / "$core_sock_timeout_secs" || return
  wait_for_unit_uds_ready spawn-node-out.service "$out_sock" /out/v1/health "$core_sock_timeout_secs" || return
  rm -f "$(phase2_rollback_marker)" || return
}
restart() {
  case $edge_mode in
  legacy) restart_legacy ;;
  go-uds) restart_go_uds ;;
  *) die "invalid SPAWN_DEPLOY_EDGE_MODE '$edge_mode'" ;;
  esac
}
sync_units_for_deploy() { SPAWN_DEPLOY_EDGE_MODE="$edge_mode" bash "$repo/deploy/sync-units.sh" --apply "$1"; }

validate_edge_mode
if [ "${1-}" = --check-phase2-cutover ]; then
  shift
  [ $# -le 1 ] || die "usage: deploy/deploy.sh --check-phase2-cutover [<units-dir>]"
  check_phase2_cutover "${1-}" || exit 1
  exit 0
fi
if [ "${BASH_SOURCE[0]}" != "$0" ]; then return 0; fi

[[ $drain_secs =~ ^[1-9][0-9]*$ ]] && [ "${#drain_secs}" -le 5 ] && [ "$drain_secs" -le 86400 ] ||
  die "SPAWN_DEPLOY_DRAIN_SECS must be a whole number of seconds from 1 to 86400, not '$drain_secs'; \
nothing was done, and an owner's hold on $missions stays held (deploy again, or: spawn mission release --source $missions)"
[[ $mirror_secs =~ ^[1-9][0-9]?$ ]] && [ "$mirror_secs" -le 60 ] ||
  die "SPAWN_DEPLOY_MIRROR_SECS must be a whole number of seconds from 1 to 60, not '$mirror_secs'; \
nothing was done, and an owner's hold on $missions stays held (deploy again, or: spawn mission release --source $missions)"

[ -d "$live" ] || die "no live directory $live"
exec 9>>"$live/deploy.lock"
flock -n 9 || die "another deploy holds $live/deploy.lock"
locked=1
last_error=""
die() {
  last_error=$*
  echo "$PROG: error: $*" >&2
  exit 1
}

check_env_file() {
  local file=$1 line number=0 name value why
  local hold="Nothing was done, and an owner's hold on $missions stays held (deploy again, or: spawn mission release --source $missions)"
  [ -f "$file" ] || die "no $file; nothing was done, and an owner's hold on $missions stays held (deploy again, or: spawn mission release --source $missions)"
  while IFS= read -r line || [ -n "$line" ]; do
    number=$((number + 1))
    why=
    if [[ $line == *$'\r' ]]; then
      why="the line ends in a carriage return (CRLF): systemd's EnvironmentFile drops it, a shell keeps it in the value; save the file with LF line ends"
    elif [[ $line =~ ^[[:space:]]*$ ]]; then
      continue
    elif [[ $line =~ ^[[:space:]]*# ]]; then
      [[ $line == *\\ ]] || continue
      why="a # comment that ends in a backslash: systemd's EnvironmentFile continues it onto the next line, a shell does not"
    elif [[ $line =~ ^[[:space:]]*export[[:space:]] ]]; then
      why="a line that begins with 'export ': systemd's EnvironmentFile does not read it as an assignment, so the units would not get the variable a shell sets; write it as NAME=value"
    elif [[ $line =~ ^[A-Za-z_][A-Za-z0-9_]*= ]]; then
      name=${line%%=*}
      value=${line#"$name="}
      if [[ -z $value ]]; then continue
      elif [[ $value == \'* ]]; then
        [[ $value =~ ^\'[^\']*\'$ ]] && continue
        why="a value that opens a single quote but is not one '...' with no ' inside"
      elif [[ $value == \"* ]]; then
        [[ $value =~ ^\"[^\"\$\`\\]*\"$ ]] && continue
        why="a value that opens a double quote but is not one \"...\" with no \$, backquote, \" or backslash inside"
      elif [[ $value == *[[:space:]\$\`\;\&\|\(\)\<\>\"\'\\~]* ]]; then
        why="an unquoted value with whitespace or one of \$ backquote ; & | ( ) < > \" ' backslash ~, which a shell reads otherwise than systemd's EnvironmentFile; quote the value with '...'"
      else continue; fi
    else
      why="not NAME=value, a # comment or a blank line, so systemd's EnvironmentFile and this deploy's shell may read it differently"
    fi
    die "$file:$number: $why. $hold"
  done <"$file"
}
check_env_file "$live/spawn.env"

release_hold() {
  local released hold
  if released=$(set -a && . "$live/spawn.env" && set +a &&
    "$live/bin/spawn" mission release --source "$missions" 2>&1); then
    hold=$(printf '%s' "$released" | jq -r '.released // empty' 2>/dev/null) || hold=""
    if [ -n "$hold" ]; then
      say "released the owner's hold $hold on $missions (tasks waiting behind it: $(printf '%s' "$released" | jq -c '.waiting' 2>/dev/null || echo '?'))"
    fi
  else
    printf 'deploy: could not release the owner'\''s hold on %s (%s); it expires on its own, or: spawn mission release --source %s\n' \
      "$missions" "$(printf '%s' "$released" | head -c 300 | tr '\n' ' ')" "$missions" >&2
  fi
  return 0
}

publish_mirror() {
  [ -n "${mirror-}" ] || return 0
  local shown out code=0 theirs="" left start=$SECONDS
  shown=$(printf '%s' "$mirror" | sed -E 's#^([A-Za-z0-9+.-]+://)[^/]*@#\1#') || shown="(SPAWN_DEPLOY_MIRROR)"
  out=$(LC_ALL=C GIT_TERMINAL_PROMPT=0 timeout --kill-after=5 "$mirror_secs" \
    git --git-dir="$missions" push -q --no-follow-tags "$mirror" "$head:refs/heads/main" 2>&1 </dev/null) || code=$?
  case $code in
  0) say "published main $head to the mirror $shown" ;;
  124 | 137)
    printf 'deploy: the mirror %s did not take main %s within %s s (SPAWN_DEPLOY_MIRROR_SECS); not published, the deploy is live\n' \
      "$shown" "$head" "$mirror_secs" >&2
    ;;
  *)
    if [[ $out == *"[rejected]"* ]]; then
      left=$((mirror_secs - (SECONDS - start)))
      [ "$left" -ge 1 ] && theirs=$(GIT_TERMINAL_PROMPT=0 timeout --kill-after=5 "$left" \
        git --git-dir="$missions" ls-remote "$mirror" refs/heads/main 2>/dev/null </dev/null | cut -f1) || theirs=""
      printf 'deploy: the mirror %s refused main %s: its main is %s, which %s does not contain; never forced, so not published (the deploy is live): bring the two together by hand\n' \
        "$shown" "$head" "${theirs:-not known (it did not answer)}" "$head" >&2
    else
      printf 'deploy: could not publish main %s to the mirror %s (git push exit %s: %s); the deploy is live\n' \
        "$head" "$shown" "$code" "$(printf '%s' "${out//"$mirror"/$shown}" | head -c 300 | tr '\n' ' ')" >&2
    fi
    ;;
  esac
  return 0
}

export_dir=${TMPDIR:-/tmp}/spawn-deploy-export-$(id -u)
stopped=0 completing_at_start=0 controller_activated=0
on_exit() {
  local status=$?
  rm_tree "$export_dir" "$live/bin/spawn.staged" "$live/bin/spawn-hc.staged" "$live/bin/spawn-node-gateway.staged" "$live/web.staged"
  [ -z "${cutover_dir-}" ] || rm_tree "$cutover_dir"
  if [ "$controller_activated" != 1 ] && [ -n "${controller_dir-}" ]; then
    rm -f -- "$(dirname "$controller_dir")/.pins/$(basename "$controller_dir").$$" 2>/dev/null || true
  fi
  if [ "$status" -ne 0 ] && [ "$stopped" = 1 ]; then
    printf "deploy: failed (exit %s); restarting the services\n" "$status" >&2
    [ "$completing_at_start" = 1 ] || (complete_pending) || printf "deploy: the pending deploy is not complete: %s\n" "$pending" >&2
    if [ "$edge_mode" = go-uds ]; then
      systemctl --user restart spawn-loop spawn-integrate || printf "deploy: the restart failed too: systemctl --user status spawn-integrate\n" >&2
    else
      restart || printf "deploy: the restart failed too: systemctl --user status spawn-integrate\n" >&2
    fi
  fi
  release_hold
  record_finished "$status"
  [ "$status" -ne 0 ] || publish_mirror || true
}
record_finished() {
  [ "${locked-}" = 1 ] || return 0
  local ok=true reason="" commit out
  commit=${head:-$(git rev-parse HEAD 2>/dev/null)} || commit=""
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || { printf 'deploy: no commit to record how the deploy ended\n' >&2; return 0; }
  if [ "$1" -ne 0 ]; then
    ok=false
    reason=$(printf '%s' "${last_error:-exit $1}" | sed -E 's#[A-Za-z][A-Za-z0-9+.-]*://[^[:space:]]*#<url>#g' | head -c 500)
  fi
  if ! out=$(set -a && . "$live/spawn.env" && set +a &&
    "$live/bin/spawn" mission deployed --head "$commit" --ok "$ok" \
      --by "$([ -n "${on_main-}" ] && echo landing || echo owner)" --reason "$reason" 2>&1); then
    printf 'deploy: could not record how the deploy ended (%s)\n' "$(printf '%s' "$out" | head -c 300 | tr '\n' ' ')" >&2
  fi
  return 0
}
trap on_exit EXIT

landed="" on_main=""
[ "${1-}" = --landed ] && { landed=1; shift; }
if [ "${1-}" = --main ] && [ $# -eq 1 ]; then
  on_main=1
  shift
  set -- /dev/null
fi
[ $# -eq 1 ] || die "usage: deploy/deploy.sh <verdict-file> | --landed <outcome-file> | --main (see the header)"
verdict_file=$1
[ -n "$on_main" ] || [ -f "$verdict_file" ] || die "no ${landed:+outcome}${landed:-verdict} file $verdict_file"
field() { jq -er --arg name "$1" '.[$name] // empty | strings' "$verdict_file"; }
outcome_field() { jq -er --arg name "$1" '.outcome[$name] // empty | strings' "$verdict_file"; }

mkdir -p "$target"
for dir in "${TMPDIR:-/tmp}" "$target"; do
  free=$(df -P -BG "$dir" | awk 'NR == 2 { sub("G", "", $4); print $4 }')
  [ "$free" -ge "$min_free_gb" ] ||
    die "$dir has ${free} GB free, the deploy needs $min_free_gb (SPAWN_DEPLOY_MIN_FREE_GB): free some space first"
done

mirror_env=${SPAWN_DEPLOY_MIRROR+set} mirror=${SPAWN_DEPLOY_MIRROR-}
edge_mode_env=${SPAWN_DEPLOY_EDGE_MODE+set} edge_mode=${SPAWN_DEPLOY_EDGE_MODE:-legacy}
set -a
# shellcheck disable=SC1091
. "$live/spawn.env"
set +a
[ -n "$mirror_env" ] || mirror=${SPAWN_DEPLOY_MIRROR-}
[ -n "$edge_mode_env" ] || edge_mode=${SPAWN_DEPLOY_EDGE_MODE:-legacy}
validate_edge_mode
if [ "$edge_mode" = go-uds ]; then
  check_phase2_cutover "${SPAWN_DEPLOY_UNITS_DIR:-$repo/deploy/systemd}" ||
    die "phase2 cutover precheck failed before backup; nothing was deployed and no service was touched"
fi

mirror_credential() {
  local url=$1 scheme authority
  while [[ $url =~ ^[A-Za-z0-9+.-]+::(.*)$ ]]; do url=${BASH_REMATCH[1]}; done
  [[ $url =~ ^([A-Za-z][A-Za-z0-9+.-]*)://([^/]*) ]] || return 1
  scheme=${BASH_REMATCH[1],,} authority=${BASH_REMATCH[2]}
  [[ $authority == *@* ]] || return 1
  case $scheme in http | https) return 0 ;; esac
  [[ ${authority%@*} == *:* ]]
}
if [ -n "$mirror" ]; then
  mirror_fix="put the credential in a credential helper (gh auth setup-git) or use a deploy key over ssh, never in the URL"
  mirror_fix="$mirror_fix (git passes a URL to its helpers as an argument, readable in /proc by every process on this host);"
  mirror_fix="$mirror_fix SPAWN_DEPLOY_MIRROR= (empty) in the environment deploys without the mirror"
  case $mirror in -*) die "SPAWN_DEPLOY_MIRROR starts with '-': name a URL or a remote of $missions" ;; esac
  ! mirror_credential "$mirror" ||
    die "SPAWN_DEPLOY_MIRROR is a URL that carries a credential (not printed); nothing was deployed: $mirror_fix"
  mirror_urls=$(git --git-dir="$missions" remote get-url --push --all -- "$mirror" 2>/dev/null) ||
    mirror_urls=$(git --git-dir="$missions" config --get-regexp '^url\..*\.(pushinsteadof|insteadof)$' 2>/dev/null |
      while read -r mirror_key mirror_prefix; do
        mirror_key=${mirror_key#url.}
        case $mirror in "$mirror_prefix"*) printf '%s\n' "${mirror_key%.*}${mirror#"$mirror_prefix"}" ;; esac
      done) || mirror_urls=""
  while IFS= read -r mirror_url; do
    ! mirror_credential "$mirror_url" ||
      die "the mirror $mirror (SPAWN_DEPLOY_MIRROR) is pushed to a URL that carries a credential \
(not printed; see remote.*.url, remote.*.pushurl and url.*.insteadOf in git's configuration); nothing was deployed: $mirror_fix"
  done <<<"$mirror_urls"
fi

units_supported() { LC_ALL=C grep -aqF 'gates run in systemd user units (spawn-gate-*)' "$live/bin/spawn" 2>/dev/null; }
drain_supported() { LC_ALL=C grep -aqE 'usage: spawn integrate [][a-z<> |-]*--drain' "$live/bin/spawn" 2>/dev/null; }

stop_integrator() {
  local code=0 own=${SPAWN_INTEGRATE_DRAIN_SECS:-7200} short=""
  if ! systemctl --user is-active --quiet spawn-integrate; then
    :
  elif units_supported; then
    say "stopping spawn-integrate: its gates run in systemd units of their own and keep running; the integrator that starts next adopts them and records each once"
  elif [ "${1-}" = now ]; then
    say "stopping the integrator without a drain (main must not move past the pending deploy during one); its running gates are lost"
  elif drain_supported; then
    if ! [[ $own =~ ^[1-9][0-9]{0,4}$ ]]; then
      short="the integrator's own bound (SPAWN_INTEGRATE_DRAIN_SECS) is '$own', not a bound the running integrator started with"
    elif [ "$own" -lt "$drain_secs" ]; then
      short="the integrator's own bound (SPAWN_INTEGRATE_DRAIN_SECS, $own s) is below the deploy's ($drain_secs s)"
    fi
    [ -z "$short" ] ||
      printf 'deploy: warning: %s: it stops the gates still running at its bound, unjudged, and the drain still ends well\n' "$short" >&2
    say "draining spawn-integrate: no new gate starts; waiting up to $drain_secs s (SPAWN_DEPLOY_DRAIN_SECS) for the running gates to record their verdicts"
    timeout --kill-after=30 "$drain_secs" "$live/bin/spawn" integrate --drain 2>&1 | sed 's/^/deploy:   /' || code=$?
    case $code in
    0)
      if [ -z "$short" ]; then
        say "drained: every gate that was running recorded its verdict"
      else
        say "the drain ended, by the integrator's own bound or with every gate judged (an integrator.drain_expired record names the gates it stopped): $short"
      fi
      ;;
    124 | 137) say "the drain reached its bound ($drain_secs s): the gates still running stop with the integrator, unjudged" ;;
    *) say "the drain failed (exit $code): stopping the integrator as before; its running gates are lost" ;;
    esac
  else
    say "the installed binary cannot drain (no \`spawn integrate --drain\`): stopping the integrator; its running gates are lost"
  fi
  systemctl --user stop spawn-integrate
}

complete_pending() {
  [ -f "$pending" ] || return 0
  local from to main moved
  read -r from to <"$pending" || true
  [[ $from =~ ^[0-9a-f]{40}$ && $to =~ ^[0-9a-f]{40}$ ]] ||
    die "$pending does not hold two commits; read it and remove it by hand"
  main=$(git --git-dir="$missions" rev-parse main)
  if [ "$main" = "$to" ]; then
    moved=$("$live/bin/spawn" mission moved --source "$missions" --from "$from" --to "$to") ||
      die "spawn mission moved --from $from --to $to failed; $pending stays for the next deploy"
    rm -f "$pending"
    say "completed the pending deploy: main $from -> $to; $(printf '%s' "$moved" | jq -r '.missions') mission(s) took it as baseline"
  elif [ "$main" = "$from" ]; then
    rm -f "$pending"
    say "the pending deploy of $to never moved main (still $from); dropped it"
  else
    die "a deploy of $from -> $to is pending, but the missions main is $main; record it by hand (spawn mission moved --source $missions --from <old> --to <new>) and remove $pending"
  fi
}

# Kept as one heredoc: crates/spawn-cli/src/integrate/database_tests.rs executes this SQL directly.
landing_cutover_sql=$(cat <<'CUTOVER_SQL'
select t.id, m.sources ->> 0, t.candidate
  from mission_tasks t join mission_missions m on m.id = t.mission_id
 where t.state = 'landing' and t.candidate is not null and m.sources ->> 0 is not null
   and not exists (
         select 1 from spawn_events e
          where e.session_id = 'session_control' and e.event_name = 'control.recorded'
            and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
            and e.kind -> 'detail' -> 'record' ->> 'id' = t.id::text
            and e.kind -> 'detail' -> 'record' ->> 'verdict' = 'accepted'
            and e.kind -> 'detail' -> 'record' ->> 'candidate' = t.candidate
            and (e.kind -> 'detail' -> 'record') ? 'project')
 order by t.id
CUTOVER_SQL
)

cutover_dir=""
remote_main_holds() {
  local source=$1 commit=$2 status=2 found=0
  cutover_dir=$(mktemp -d "${TMPDIR:-/tmp}/spawn-cutover.XXXXXX") || return 2
  if git init -q --bare "$cutover_dir/main.git" &&
    { git -C "$cutover_dir/main.git" fetch -q --no-tags --filter=blob:none -- "$source" refs/heads/main 2>/dev/null </dev/null ||
      git -C "$cutover_dir/main.git" fetch -q --no-tags -- "$source" refs/heads/main </dev/null; } &&
    git -C "$cutover_dir/main.git" rev-list FETCH_HEAD >"$cutover_dir/history"; then
    grep -Fxq -- "$commit" "$cutover_dir/history" || found=$?
    case $found in 0) status=0 ;; 1) status=1 ;; esac
  fi
  rm_tree "$cutover_dir"
  cutover_dir=""
  return "$status"
}

check_landing_cutover() {
  local rows task source candidate main held
  rows=$(with_db "$SPAWN_DATABASE_URL" env PGOPTIONS='-c default_transaction_read_only=on' \
    psql -XAtq -v ON_ERROR_STOP=1 -F $'\t' -c "$landing_cutover_sql") ||
    die "could not read the landing tasks for the landing cutover (#363); nothing was installed"
  while IFS=$'\t' read -r task source candidate; do
    [ -n "$task" ] || continue
    main=$(git ls-remote --heads -- "$source" refs/heads/main | awk -F '\t' '$2 == "refs/heads/main" { print $1 }') ||
      die "task $task is landing on $source, whose main cannot be read for the landing cutover (#363); nothing was installed"
    held=1
    if [ "$main" = "$candidate" ]; then
      held=0
    elif [ -n "$main" ] && [ -d "$source" ]; then
      held=0
      git --git-dir="$source" merge-base --is-ancestor "$candidate" "$main" 2>/dev/null || held=$?
    elif [ -n "$main" ]; then
      held=0
      remote_main_holds "$source" "$candidate" || held=$?
      [ "$held" -ne 2 ] ||
        die "task $task is landing on $source, whose main $main could not be fetched to tell whether its candidate $candidate is already on it, for the landing cutover (#363); nothing was installed"
    fi
    if [ "$held" -eq 0 ]; then
      die "task $task is landing on $source with its candidate $candidate on main already, \
pushed under an acceptance without its project (from before #363) and not recorded yet: \
nothing was installed; the services restart on the running binary, which records it at its next pass; then deploy again"
    fi
  done <<<"$rows"
}

gateway_changed=0
install_staged_bin() { # <name> [mark_gw]
  local p=$live/bin/$1
  if [ -f "$p" ] && cmp -s "$p.staged" "$p"; then
    rm -f "$p.staged"
    return 0
  fi
  [ ! -f "$p" ] || cp "$p" "$p.prev"
  mv "$p.staged" "$p"
  [ "${2-}" != gw ] || gateway_changed=1
}
install_build() {
  install_staged_bin spawn
  install_staged_bin spawn-hc
  install_staged_bin spawn-node-gateway gw
  if [ -d "$live/web" ] && diff -rq "$live/web.staged" "$live/web" >/dev/null; then
    rm_tree "$live/web.staged"
  else
    rm_tree "$live/web.prev"
    [ ! -d "$live/web" ] || mv "$live/web" "$live/web.prev"
    mv "$live/web.staged" "$live/web"
  fi
  say "installed $("$live/bin/spawn" version 2>/dev/null || echo "$head") and the UI"
}

if [ -f "$pending" ]; then
  say "a deploy is pending ($(cat "$pending")); completing it"
  stopped=1 completing_at_start=1
  stop_integrator now
  complete_pending
  systemctl --user start spawn-integrate
  stopped=0 completing_at_start=0
fi

[ -z "$(git status --porcelain --untracked-files=no)" ] || die "the tree has uncommitted changes"
head=$(git rev-parse HEAD)
old=$(git --git-dir="$missions" rev-parse main)
if [ -n "$on_main" ]; then
  [ "$old" = "$head" ] || die "the missions main is $old, not HEAD $head: --main deploys the missions main itself"
  main_landing=$(set -a && . "$live/spawn.env" && set +a &&
    "$live/bin/spawn" mission landing --source "$missions") ||
    die "could not read main's landing from the store (above)"
  [ "$(printf '%s' "$main_landing" | jq -r '.main')" = "$head" ] ||
    die "the missions main moved since HEAD was read: deploy again"
  landing_record=$(printf '%s' "$main_landing" | jq -r '.landing.record // empty')
  [ -n "$landing_record" ] ||
    die "no gate-accepted landing of $head on $missions in the store (a task.landed, or a source.moved with verdict accepted): deploy it with a verdict file"
  landing_ev=$(printf '%s' "$main_landing" | jq -r '.landing.event')
  landing_ref=$(printf '%s' "$main_landing" | jq -r 'if .landing.task != null then "task \(.landing.task)" else "request \(.landing.request)" end')
  say "HEAD $head is main, landed by $landing_record (event $landing_ev, $landing_ref): no push, no move to record"
elif [ -n "$landed" ]; then
  state=$(field state) || die "$verdict_file holds no push state"
  [ "$state" = applied ] || die "the owner's push is $state, not applied"
  [ "$(outcome_field type)" = source.moved ] || die "$verdict_file's outcome is no source.moved"
  [ "$(outcome_field verdict)" = accepted ] ||
    die "the owner's push landed without a gate's acceptance (verdict $(outcome_field verdict || echo none)): deploy with a verdict file"
  moved_source=$(outcome_field source) || die "$verdict_file's outcome names no source"
  [ "$(readlink -f "$moved_source")" = "$(readlink -f "$missions")" ] ||
    die "the owner's push landed on $moved_source, not on $missions"
  landed_to=$(outcome_field to) || die "$verdict_file's outcome names no commit"
  [ "$landed_to" = "$head" ] || die "the owner's push landed $landed_to, HEAD is $head: check it out (git merge --ff-only $landed_to)"
  [ "$old" = "$head" ] ||
    die "the missions main is $old, not the landed $head: main moved since the landing; push and deploy again"
  say "HEAD $head landed by the owner's gated push (request $(jq -r '.request // "?"' "$verdict_file")): no push, no move to record"
else
  verdict=$(field verdict) || die "$verdict_file holds no verdict"
  candidate=$(field candidate) || die "$verdict_file names no candidate: run the gate again"
  base=$(field base) || die "$verdict_file names no base: run the gate again"
  [ "$verdict" = accepted ] || die "the gate's verdict is $verdict, not accepted"
  [ "$candidate" = "$head" ] || die "the verdict is for $candidate, HEAD is $head"
  [ "$base" = "$old" ] || die "the verdict judged against $base, the missions main is $old: run the gate again"
fi
git cat-file -e "$old^{commit}" 2>/dev/null || git fetch -q "$missions" main
git merge-base --is-ancestor "$old" "$head" || die "HEAD does not contain the missions main $old: merge it first"
tracked_modules=$(git ls-tree -r --name-only "$head" | grep -E '(^|/)node_modules/' | head -n 3) || true
[ -z "$tracked_modules" ] ||
  die "HEAD tracks files under node_modules/ ($(printf '%s' "$tracked_modules" | tr '\n' ' ')...): remove them from the commit"

dump=$live/backups/spawn-$(date +%Y%m%d-%H%M%S).dump
with_db "$SPAWN_DATABASE_URL" pg_dump -Fc -f "$dump"
say "backup $dump ($(stat -c %s "$dump") bytes)"

rm_tree "$export_dir"
mkdir -m 700 "$export_dir"
git archive "$head" | tar -x -m -C "$export_dir"
node_modules=$(readlink -f "$repo/web/node_modules") || die "no web/node_modules in $repo: install the UI's dependencies"
[ -d "$node_modules" ] || die "no web/node_modules in $repo: install the UI's dependencies"
ln -s "$node_modules" "$export_dir/web/node_modules"
sandbox_rw "$export_dir" "$target"
sandbox_ro "$node_modules"
sandbox_env CARGO_TARGET_DIR "$target"
sandbox_env SPAWN_BUILD_SHA "$(git rev-parse --short=12 "$head")"
say "fetching every target's crates (cargo fetch --locked)"
(cd "$export_dir" && cargo fetch --locked -q)
sandbox_run "$export_dir" cargo build --release -q
sandbox_run "$export_dir/web" sh -c 'node --test test/liveTopics.test.ts &&
  ./node_modules/.bin/tsc --noEmit &&
  ./node_modules/.bin/vite build --config vite.config.ts --configLoader runner --logLevel warn --outDir "$1" --emptyOutDir' \
  sh "$export_dir/web-dist"
cp "$target/release/spawn" "$live/bin/spawn.staged"
cp "$target/release/spawn-hc" "$live/bin/spawn-hc.staged"
cp "$target/release/spawn-node-gateway" "$live/bin/spawn-node-gateway.staged"

# Stage and re-verify all 3 pinned spawn-gate slots (tested literally by deploy/test-deploy.sh).
gate_stage_dir=$export_dir/.gate-stage
mkdir -m 0700 "$gate_stage_dir" || die "cannot create the private gate staging directory"
gate_fetcher=$repo/scripts/rsi/gate-fetch.sh
gate_staged=$gate_stage_dir/spawn-gate
gate_bin=$("$gate_fetcher" --install-to spawn-gate "$gate_staged") ||
  die "could not fetch, stage, and reverify the pinned standalone spawn-gate"
[ "$gate_bin" = "$gate_staged" ] || die "gate-fetch staged an unexpected path: $gate_bin"
"$gate_fetcher" --verify-file spawn-gate "$gate_staged" ||
  die "the staged spawn-gate does not match the protected release size and SHA-256"
gate_x86_staged=$gate_stage_dir/spawn-gate-linux-x86_64
gate_x86_bin=$("$gate_fetcher" --platform linux-x86_64 --install-to spawn-gate "$gate_x86_staged") ||
  die "could not fetch, stage, and reverify the pinned linux-x86_64 spawn-gate"
[ "$gate_x86_bin" = "$gate_x86_staged" ] || die "gate-fetch staged an unexpected linux-x86_64 path: $gate_x86_bin"
"$gate_fetcher" --platform linux-x86_64 --verify-file spawn-gate "$gate_x86_staged" ||
  die "the staged spawn-gate-linux-x86_64 does not match the protected release size and SHA-256"
gate_arm_staged=$gate_stage_dir/spawn-gate-linux-aarch64
gate_arm_bin=$("$gate_fetcher" --platform linux-aarch64 --install-to spawn-gate "$gate_arm_staged") ||
  die "could not fetch, stage, and reverify the pinned linux-aarch64 spawn-gate"
[ "$gate_arm_bin" = "$gate_arm_staged" ] || die "gate-fetch staged an unexpected linux-aarch64 path: $gate_arm_bin"
"$gate_fetcher" --platform linux-aarch64 --verify-file spawn-gate "$gate_arm_staged" ||
  die "the staged spawn-gate-linux-aarch64 does not match the protected release size and SHA-256"

controller_dir=$(SPAWN_BIN=$live/bin/spawn.staged SPAWN_CONTROLLER_PIN_PID=$$ bash "$repo/deploy/controller.sh" build spawn \
  "$(git rev-parse --absolute-git-dir)" "$head" "$node_modules" "$gate_bin" \
  --gate-linux-x86_64 "$gate_x86_staged" --gate-linux-aarch64 "$gate_arm_staged")
[ -n "$controller_dir" ] && [ -f "$controller_dir/.controller" ] ||
  die "controller build did not print a built controller directory"
rm_tree "$live/web.staged"
cp -r "$export_dir/web-dist" "$live/web.staged"

stopped=1
stop_integrator
[ "$(git --git-dir="$missions" rev-parse main)" = "$old" ] ||
  die "the missions main moved during the deploy: run the gate on the new main and deploy again"
"$live/bin/spawn.staged" init-db >/dev/null
check_landing_cutover
install_build
SPAWN_BIN=$live/bin/spawn SPAWN_CONTROLLER_PIN_PID=$$ bash "$repo/deploy/controller.sh" activate spawn "$controller_dir"
controller_activated=1
if [ "$old" != "$head" ]; then
  printf '%s %s\n' "$old" "$head" >"$pending.tmp"
  mv "$pending.tmp" "$pending"
  git push -q "$missions" "$head:refs/heads/main"
  moved=$("$live/bin/spawn" mission moved --source "$missions" --from "$old" --to "$head")
  rm -f "$pending"
  say "main $old -> $head; $(printf '%s' "$moved" | jq -r '.missions') mission(s) took it as baseline"
fi

if [ "$edge_mode" = go-uds ]; then
  check_phase2_cutover "$live/controllers/spawn/deploy/systemd" ||
    die "the deploy is live at $head, but deployed Phase 2 units failed cutover precheck"
fi
units_status=0
units_out=$(SPAWN_DEPLOY_EDGE_MODE="$edge_mode" bash "$repo/deploy/sync-units.sh" --apply "$live/controllers/spawn/deploy/systemd") || units_status=$?
[ -z "$units_out" ] || printf '%s\n' "$units_out" | sed 's/^/deploy: /'
[ "$units_status" = 0 ] ||
  die "the deploy is live at $head, but its systemd units are not all installed (above): deploy/sync-units.sh --check"
restart
stopped=0
say "restarted; live at $head"

warm_base_cache() {
  local pid controller log assignment name keep=() cached host_jobs="" slots_dir
  controller=$(readlink -f "$live/controllers/spawn") && [ -f "$controller/scripts/rsi/gate.sh" ] || {
    say "base cache: no controller at $live/controllers/spawn; not warmed"
    return 0
  }
  pid=$(systemctl --user show -p MainPID --value spawn-integrate 2>/dev/null) || pid=""
  if ! [[ $pid =~ ^[1-9][0-9]*$ ]]; then
    say "base cache: spawn-integrate is not running; not warmed"
    return 0
  fi
  local env_file=${SPAWN_GATE_ENV_FILE:-$HOME/.config/spawn/gate-env} first="" waited=0
  while :; do
    first=""
    [ -r "$env_file" ] && IFS= read -r -d '' first <"$env_file" || true
    [ "$first" != "SPAWN_INTEGRATE_PID=$pid" ] || break
    if [ "$waited" -ge 30 ]; then
      say "base cache: $env_file is not the running integrator's (pid $pid; is SPAWN_GATE_ENV_FILE in its unit?); not warmed"
      return 0
    fi
    sleep 1
    waited=$((waited + 1))
  done
  # shellcheck source=scripts/pg-url.sh
  . "$controller/scripts/pg-url.sh"
  local own="" test_url="" home=$HOME
  # shellcheck source=deploy/gate-env.sh
  . "$repo/deploy/gate-env.sh"
  gate_env_read "$env_file"
  if [ -z "$own" ] && [ -n "$test_url" ]; then
    local owner_server="" test_server=""
    pg_url_parse "${SPAWN_DATABASE_URL-}" && owner_server="$pg_url_host:$pg_url_port"
    pg_url_parse "$test_url" && test_server="$pg_url_host:$pg_url_port"
    if [ -n "$test_server" ] && [ "$test_server" != "$owner_server" ]; then
      keep+=("SPAWN_TEST_DATABASE_URL=$test_url")
    fi
  fi
  for assignment in "${keep[@]}"; do
    case $assignment in SPAWN_GATE_HOST_JOBS=*) host_jobs=${assignment#*=} ;; esac
  done
  if [[ $host_jobs =~ ^[1-9][0-9]*$ ]]; then
    slots_dir=$home/.cache/spawn/gate-slots
    if mkdir -p "$slots_dir" && chmod 700 "$slots_dir" 2>/dev/null &&
      printf '%s\n' "$host_jobs" >"$slots_dir/host_jobs.new" &&
      mv -f "$slots_dir/host_jobs.new" "$slots_dir/host_jobs"; then
      say "host scenario slots: $host_jobs (stated in $slots_dir/host_jobs)"
    else
      say "host scenario slots: could not write $slots_dir/host_jobs; gates fall back to SPAWN_GATE_HOST_JOBS"
    fi
  fi
  mkdir -p "$live/gate-warm"
  find "$live/gate-warm" -maxdepth 1 -name '*.log' -type f -mtime +7 -delete 2>/dev/null || true
  log=$live/gate-warm/$head.log
  local unit=spawn-warm-base-${head:0:12}-$$ assignments=$live/gate-warm/$head.$$.env
  if detach_assignments "$assignments" "${keep[@]}" &&
    echo "deploy: base-only gate of $head, started $(date -Is) as $unit" >>"$log" &&
    detach_start "$unit" "$log" "$assignments" \
      sh "$controller/scripts/rsi/gate.sh" --base-only "$missions" "$head" "$controller/rsi/scenarios"; then
    rm -f "$assignments"
    cached=${home}/.cache/spawn/gate-base
    say "base cache: warming it for $head in the unit $unit, with ${own:-the shared test server}: log $log, results in $cached"
    return 0
  fi
  rm -f "$assignments"
  (
    exec 8>&- 9>&- </dev/null >>"$log" 2>&1
    local fd
    for fd in /proc/"$BASHPID"/fd/*; do
      fd=${fd##*/}
      case $fd in 0 | 1 | 2 | 255) ;; *) exec {fd}>&- 2>/dev/null || true ;; esac
    done
    for name in $(compgen -e); do unset "$name" 2>/dev/null || true; done
    for assignment in "${keep[@]}"; do export "$assignment"; done
    echo "deploy: base-only gate of $head, started $(date -Is)"
    exec setsid sh "$controller/scripts/rsi/gate.sh" --base-only "$missions" "$head" "$controller/rsi/scenarios"
  ) &
  cached=${home}/.cache/spawn/gate-base
  say "base cache: warming it for $head in the background (pid $!), with ${own:-the shared test server}: log $log, results in $cached"
}
warm_base_cache || say "base cache: not warmed (above)"

install_if_changed() { # <mode> <src> <dst> <label>
  if ! cmp -s "$2" "$3"; then install -m "$1" "$2" "$3"; say "installed $4"; fi
}
install_if_changed 644 "$export_dir/scripts/storage-extents.py" "$live/bin/storage-extents.py" storage-extents.py
collector=$export_dir/scripts/redact/secret-values.py emitter=$export_dir/scripts/redact/emit-locations.py
if [ -f "$collector" ]; then
  install_if_changed 644 "$collector" "$live/bin/secret-values.py" secret-values.py
  if [ -f "$emitter" ]; then install_if_changed 755 "$emitter" "$live/bin/emit-locations.py" emit-locations.py; fi
  if ! python3 -I -B -c 'import ast, sys; [ast.parse(open(p, "rb").read(), filename=p) for p in sys.argv[1:]]' \
    "$live/bin/secret-values.py" "$live/bin/emit-locations.py" >/dev/null 2>&1; then
    echo "deploy: installed redact scripts in $live/bin failed python3 syntax check" >&2
    exit 1
  fi
  scanner_dir=${SPAWN_DEPLOY_SCANNER_DIR-/var/tmp/spawn}
  if [ -f "$scanner_dir/secret-values.py" ] && ! cmp -s "$collector" "$scanner_dir/secret-values.py"; then
    if install -m 600 "$collector" "$scanner_dir/.secret-values.py.new" &&
      mv -f "$scanner_dir/.secret-values.py.new" "$scanner_dir/secret-values.py"; then
      say "installed secret-values.py for the push scan in $scanner_dir"
    else
      say "the push scan's secret-values.py in $scanner_dir was not replaced (above)"
    fi
  fi
  redact_dir=${SPAWN_DEPLOY_REDACT_DIR-/usr/local/lib/spawn/redact}
  if [ -f "$redact_dir/secret-values.py" ] && ! cmp -s "$collector" "$redact_dir/secret-values.py"; then
    say "$redact_dir/secret-values.py differs from the deployed collector; as root: install -m 644 $live/bin/secret-values.py $redact_dir/secret-values.py"
  fi
  if [ -f "$emitter" ]; then
    if [ -f "$redact_dir/emit-locations.py" ]; then
      if ! cmp -s "$emitter" "$redact_dir/emit-locations.py"; then
        say "$redact_dir/emit-locations.py differs from the deployed emitter; as root: install -m 755 $live/bin/emit-locations.py $redact_dir/emit-locations.py"
      fi
    elif [ -d "$redact_dir" ]; then
      say "$redact_dir/emit-locations.py is missing (fallback uses secret-values.py / $live/bin); as root: install -m 755 $live/bin/emit-locations.py $redact_dir/emit-locations.py"
    fi
  fi
fi

relays_failed=0
try_restart_unit() { # <unit> <what> [suffix]
  local unit=$1 what=$2 suffix=${3-} rc=0
  systemctl --user try-restart "$unit" || rc=$?
  case $rc in
  0) say "installed $what$suffix" ;;
  5) say "installed $what (unit $unit is not installed: nothing restarted)" ;;
  *)
    printf 'deploy: installed %s, but restarting %s failed (exit %s): systemctl --user status %s\n' \
      "$what" "$unit" "$rc" "$unit" >&2
    relays_failed=1
    ;;
  esac
}
for relay in jev-relay model-relay; do
  what=$relay.py
  if cmp -s "$export_dir/scripts/$relay.py" "$live/bin/$relay.py"; then
    [ "$edge_mode" != go-uds ] || [ "$relay" != jev-relay ] || continue
    grep -qxF "units: installed spawn-$relay.service" <<<"$units_out" || continue
    what="its unit spawn-$relay.service"
  else
    install -m 755 "$export_dir/scripts/$relay.py" "$live/bin/$relay.py"
  fi
  [ "$edge_mode" != go-uds ] || [ "$relay" != jev-relay ] || continue
  try_restart_unit "spawn-$relay" "$what"
done
gw_what=""
if [ "$edge_mode" = legacy ]; then
  if [ "$gateway_changed" = 1 ]; then
    gw_what=spawn-node-gateway
  elif grep -qxF "units: installed spawn-node-gateway.service" <<<"$units_out"; then
    gw_what="its unit spawn-node-gateway.service"
  fi
fi
[ -z "$gw_what" ] || try_restart_unit spawn-node-gateway "$gw_what" " (spawn-node-gateway restarted)"
[ "$relays_failed" = 0 ] || die "the deploy is live at $head, but a relay or the node gateway did not restart (above)"
