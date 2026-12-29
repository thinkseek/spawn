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
repo=$(git rev-parse --show-toplevel 2>/dev/null || (cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P))
cd "$repo"
# shellcheck source=deploy/backup/lib.sh
. "$repo/deploy/backup/lib.sh"
# shellcheck source=scripts/sandbox.sh
. "$repo/scripts/sandbox.sh"
# shellcheck source=deploy/detach.sh
. "$repo/deploy/detach.sh"

say() { printf 'deploy: %s\n' "$*"; }
clean_env() { # run an untrusted step with only a minimal non-secret allowlist (env -i)
  local -a env_args=(env -i "PATH=${PATH:-/usr/local/bin:/usr/bin:/bin}")
  local name
  for name in HOME TMPDIR CARGO_HOME RUSTUP_HOME XDG_CACHE_HOME SPAWN_GATE_CACHE SPAWN_GATE_BIN SPAWN_CHECK_BIN LANG LC_ALL; do
    [ -z "${!name+x}" ] || env_args+=("$name=${!name}")
  done
  "${env_args[@]}" "$@"
}
die_hold() { die "$*; nothing was done, and an owner's hold on $missions stays held (deploy again, or: spawn mission release --source $missions)"; }

validate_edge_mode() {
  case $edge_mode in legacy | go-uds) ;; *) die_hold "SPAWN_DEPLOY_EDGE_MODE must be 'legacy' or 'go-uds', not '$edge_mode'" ;; esac
  [[ $core_sock_timeout_secs =~ ^[1-9][0-9]*$ ]] && [ "${#core_sock_timeout_secs}" -le 3 ] && [ "$core_sock_timeout_secs" -le 300 ] ||
    die "SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS must be 1..300, not '$core_sock_timeout_secs'"
}
node_edge_env_path() { printf '%s' "${SPAWN_NODE_EDGE_ENV:-$HOME/.config/spawn/node-edge.env}"; }
file_mode_octal() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1" 2>/dev/null || true; }
nearest_existing_path() { local d=$1; while [ ! -e "$d" ] && [ "$d" != / ] && [ "$d" != . ]; do d=$(dirname "$d"); done; printf '%s' "$d"; }

read_env_var_from_file() { # <file> <key> <out_var>
  local file=$1 key=$2 out_var=$3 val="" line="" found=0
  if [ -f "$file" ] && [ -r "$file" ]; then
    while IFS= read -r line || [ -n "$line" ]; do
      line=${line%$'\r'}; line=${line#"${line%%[![:space:]]*}"}
      case $line in "" | \#*) continue ;; export[[:space:]]*) line=${line#export}; line=${line#"${line%%[![:space:]]*}"} ;; esac
      case $line in
        "${key}="*)
          val=${line#*=}
          if [ "${#val}" -ge 2 ]; then
            case $val in \"*\") val=${val#\"}; val=${val%\"} ;; \'*\') val=${val#\'}; val=${val%\'} ;; esac
          fi
          found=1 ;;
      esac
    done <"$file"
  fi
  [ "$found" -eq 1 ] && printf -v "$out_var" '%s' "$val" || printf -v "$out_var" '%s' ""
}
valid_serve_token() { local tok=$1 LC_ALL=C; [ -n "$tok" ] && [[ $tok =~ ^[!-~]+$ ]]; }
format_serve_token_line() {
  local tok=$1 out_var=$2 esc
  case $tok in
    *\'* | *\"* | *\\* | *\#*)
      if [[ $tok != *\'* ]]; then printf -v "$out_var" "SPAWN_SERVE_TOKEN='%s'" "$tok"
      else esc=${tok//\\/\\\\}; esc=${esc//\"/\\\"}; printf -v "$out_var" 'SPAWN_SERVE_TOKEN="%s"' "$esc"; fi ;;
    *) printf -v "$out_var" 'SPAWN_SERVE_TOKEN=%s' "$tok" ;;
  esac
}
precheck_fail() { printf 'deploy: precheck failed: %s\n' "$*" >&2; }
check_node_edge_env_clean() {
  local f=$1 p=$2
  [ ! -L "$f" ] && { [ ! -e "$f" ] || [ -f "$f" ]; } || { printf '%s %s must be a regular file, not a symlink\n' "$p" "$f" >&2; return 1; }
  if [ -f "$f" ]; then
    [ -r "$f" ] || { printf '%s %s is not readable\n' "$p" "$f" >&2; return 1; }
    ! grep -qiE 'DATABASE_URL|spawn\.env' "$f" || { printf '%s %s violates zero-DB boundary (contents not printed)\n' "$p" "$f" >&2; return 1; }
  fi
}

check_phase2_edge_auth() {
  local spawn_env=$live/spawn.env edge_env edge_dir parent spawn_tok="" edge_tok=""
  edge_env=$(node_edge_env_path) edge_dir=$(dirname "$edge_env")
  check_node_edge_env_clean "$edge_env" "deploy: precheck failed:" || return 1
  [ ! -e "$spawn_env" ] || [ -r "$spawn_env" ] || { precheck_fail "$spawn_env is not readable"; return 1; }
  read_env_var_from_file "$spawn_env" SPAWN_SERVE_TOKEN spawn_tok
  if [ -n "$spawn_tok" ]; then
    valid_serve_token "$spawn_tok" || { precheck_fail "SPAWN_SERVE_TOKEN in $spawn_env has invalid characters (not printed)"; return 1; }
    if [ -f "$edge_env" ]; then
      read_env_var_from_file "$edge_env" SPAWN_SERVE_TOKEN edge_tok
      if [ "$edge_tok" != "$spawn_tok" ] || [ "$(file_mode_octal "$edge_env")" != "600" ]; then
        [ -w "$edge_dir" ] && [ -w "$edge_env" ] || { precheck_fail "cannot sync SPAWN_SERVE_TOKEN into $edge_env"; return 1; }
        say "phase2 precheck: SPAWN_SERVE_TOKEN will be synced into $edge_env (0600)"
      fi
    else
      if [ -L "$edge_dir" ] && [ ! -d "$edge_dir" ]; then precheck_fail "$edge_dir is a broken symlink"; return 1; fi
      if [ -e "$edge_dir" ]; then [ -d "$edge_dir" ] && [ -w "$edge_dir" ] || { precheck_fail "$edge_dir not writable"; return 1; }
      else parent=$(nearest_existing_path "$edge_dir"); [ -d "$parent" ] && [ -w "$parent" ] || { precheck_fail "parent $parent not writable"; return 1; }; fi
      say "phase2 precheck: $edge_env will be provisioned (0600)"
    fi
  elif [ -f "$edge_env" ]; then
    read_env_var_from_file "$edge_env" SPAWN_SERVE_TOKEN edge_tok
    [ -z "$edge_tok" ] || valid_serve_token "$edge_tok" || { precheck_fail "SPAWN_SERVE_TOKEN in $edge_env has invalid characters"; return 1; }
  fi
}

sync_node_edge_env() {
  local spawn_env=$live/spawn.env edge_env edge_dir spawn_tok="" token_line="" mode="" rc=0
  edge_env=$(node_edge_env_path) edge_dir=$(dirname "$edge_env")
  check_node_edge_env_clean "$edge_env" "deploy: error:" || die "phase2 edge auth refused: $edge_env failed safety check"
  [ ! -e "$spawn_env" ] || [ -r "$spawn_env" ] || die "phase2 edge auth refused: $spawn_env is not readable"
  read_env_var_from_file "$spawn_env" SPAWN_SERVE_TOKEN spawn_tok
  [ -n "$spawn_tok" ] || return 0
  valid_serve_token "$spawn_tok" || die "phase2 edge auth refused: invalid SPAWN_SERVE_TOKEN (not printed)"
  format_serve_token_line "$spawn_tok" token_line
  (
    set -euo pipefail; umask 077; mkdir -p "$edge_dir"
    tmp=$(mktemp "$edge_dir/.node-edge.env.XXXXXX"); trap 'rm -f "$tmp"' EXIT
    if [ -f "$edge_env" ]; then
      while IFS= read -r line || [ -n "$line" ]; do
        line=${line%$'\r'}; [[ $line =~ ^[[:space:]]*(export[[:space:]]+)?SPAWN_SERVE_TOKEN= ]] && continue
        printf '%s\n' "$line" >>"$tmp"
      done <"$edge_env"
    fi
    printf '%s\n' "$token_line" >>"$tmp"; chmod 0600 "$tmp"
    grep -qiE 'DATABASE_URL|spawn\.env' "$tmp" && exit 1
    if [ -f "$edge_env" ] && cmp -s "$tmp" "$edge_env"; then rm -f "$tmp"; chmod 0600 "$edge_env"; exit 0; fi
    mv -f "$tmp" "$edge_env"; chmod 0600 "$edge_env"; exit 10
  ) || rc=$?
  case $rc in 0 | 10) ;; *) die "phase2 edge auth refused: failed to sync SPAWN_SERVE_TOKEN into $edge_env" ;; esac
  mode=$(file_mode_octal "$edge_env")
  [ -f "$edge_env" ] && [ ! -L "$edge_env" ] && ! grep -qiE 'DATABASE_URL|spawn\.env' "$edge_env" && [ "$mode" = "600" ] ||
    die "phase2 edge auth failed post-sync verification for $edge_env (mode ${mode:-unknown})"
  [ "$rc" -eq 10 ] && say "phase2 edge auth: synced SPAWN_SERVE_TOKEN into $edge_env (mode 0600)" ||
    say "phase2 edge auth: $edge_env already in sync (mode 0600)"
}

check_phase2_cutover() {
  local units_dir=${1:-${SPAWN_DEPLOY_UNITS_DIR:-$repo/deploy/systemd}}
  local unit_dir=${SPAWN_UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}
  local node_bin=${SPAWN_NODE_BIN:-$live/bin/spawn-node} bad=0 u conf
  [ -f "$node_bin" ] && [ -x "$node_bin" ] || { precheck_fail "missing executable spawn-node binary at $node_bin"; bad=1; }
  [ -d "$units_dir" ] || { precheck_fail "missing systemd units directory $units_dir"; return 1; }
  for u in spawn-core.service spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
    [ -f "$units_dir/$u" ] && [ ! -L "$units_dir/$u" ] || { precheck_fail "missing regular Phase 2 unit $units_dir/$u"; bad=1; }
  done
  for u in spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
    [ -f "$units_dir/$u" ] && grep -qiE 'spawn\.env|DATABASE_URL' "$units_dir/$u" && { precheck_fail "Go unit $units_dir/$u references PG env"; bad=1; }
    shopt -s nullglob
    for conf in "$unit_dir/${u}.d"/*.conf; do
      [ -f "$conf" ] && grep -qiE 'spawn\.env|DATABASE_URL' "$conf" && { precheck_fail "drop-in $conf references PG env"; bad=1; }
    done
    shopt -u nullglob
  done
  if [ -f "$units_dir/spawn-node-out.service" ]; then
    grep -qE '^[[:space:]]*LoadCredential=typesafe\.api-key:/run/keep/typesafe\.api-key[[:space:]]*$' "$units_dir/spawn-node-out.service" ||
      { precheck_fail "spawn-node-out.service missing LoadCredential"; bad=1; }
    grep -qE '^[[:space:]]*RestartPreventExitStatus=243[[:space:]]+78[[:space:]]*$' "$units_dir/spawn-node-out.service" ||
      { precheck_fail "spawn-node-out.service missing RestartPreventExitStatus=243 78"; bad=1; }
  fi
  check_phase2_edge_auth || bad=1
  [ "$bad" -eq 0 ] || return 1
  say "phase2 cutover precheck ok (spawn-node: $node_bin; units: $units_dir)"
}

read_unit_env_setting() { # <unit> <env-file> <key> <default> <out-var>
  local udir=${SPAWN_UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user} rdir=${XDG_RUNTIME_DIR:-/run/user/$(id -u)} val
  val=$(python3 -I - "$udir" "$1" "$2" "$3" "$4" "$HOME" "$rdir" <<'PY'
import glob, os, re, sys
udir, unit, fallback, key, default, home, rdir = sys.argv[1:]
ESC = {'a':b'\a','b':b'\b','f':b'\f','n':b'\n','r':b'\r','t':b'\t','v':b'\v','\\':b'\\','"':b'"',"'":b"'",'s':b' '}
def ok_cp(cp): return cp < 0x110000 and (cp & 0xFFFFF800) != 0xD800 and not (0xFDD0 <= cp <= 0xFDEF) and (cp & 0xFFFE) != 0xFFFE
def unesc(b, i):
    if i >= len(b): return None, i
    c = chr(b[i])
    if c in ESC: return ESC[c], i + 1
    if c == 'x' and re.fullmatch(rb'[0-9A-Fa-f]{2}', b[i+1:i+3]):
        v = int(b[i+1:i+3], 16); return (bytes([v]), i + 3) if v else (None, i)
    if '0' <= c <= '7' and re.fullmatch(rb'[0-7]{3}', b[i:i+3]):
        v = int(b[i:i+3], 8); return (bytes([v]), i + 3) if 0 < v <= 255 else (None, i)
    if c in ('u', 'U'):
        n = 4 if c == 'u' else 8
        if re.fullmatch(rb'[0-9A-Fa-f]{' + str(n).encode() + rb'}', b[i+1:i+1+n]):
            v = int(b[i+1:i+1+n], 16)
            if v and (c == 'u' or ok_cp(v)): return chr(v).encode('utf-8', 'surrogatepass'), i + 1 + n
    return None, i
def words(raw):
    out, cur, inw, q, i = [], bytearray(), False, None, 0
    while i < len(raw):
        ch = raw[i:i+1]; i += 1
        if ch == b'\\':
            dec, i = unesc(raw, i)
            if dec is None: inw, q = False, None; break
            cur.extend(dec); inw = True
        elif q is not None:
            if ch == q: q = None
            else: cur.extend(ch)
        elif ch in (b' ', b'\t', b'\n', b'\r'):
            if inw: out.append(bytes(cur)); cur.clear(); inw = False
        elif ch in (b'"', b"'"): q, inw = ch, True
        else: cur.extend(ch); inw = True
    if q is None and inw: out.append(bytes(cur))
    return out
def lines_of(p):
    out, cont, oc, bom = [], b'', False, False
    for raw in open(p, 'rb').read().split(b'\n'):
        if raw.endswith(b'\r'): raw = raw[:-1]
        if raw.lstrip(b' \t\n\r').startswith((b'#', b';')): continue
        if not bom and raw.startswith(b'\xef\xbb\xbf'): raw, bom = raw[3:], True
        raw = cont + raw
        if (len(raw) - len(raw.rstrip(b'\\'))) % 2 == 1: cont, oc = raw[:-1] + b' ', True; continue
        out.append(raw); cont, oc = b'', False
    if oc: out.append(cont)
    return out
def ef_path(raw):
    try: s = raw.decode('utf-8')
    except UnicodeDecodeError: return None
    out, i = [], 0
    while i < len(s):
        if s[i] != '%': out.append(s[i]); i += 1; continue
        if i + 1 >= len(s): return None
        sp = s[i+1]; i += 2
        if sp == '%': out.append('%')
        elif sp == 'h': out.append(home)
        elif sp == 't': out.append(rdir)
        else: return None
    p = ''.join(out).lstrip('-')
    return p if p.startswith('/') and '/../' not in f'/{p}/' else None
srcs, efs = [], []
up = os.path.join(udir, unit)
if os.path.isfile(up): srcs.append(up)
elif fallback: efs.append(fallback)
srcs.extend(sorted(p for p in glob.glob(os.path.join(udir, unit + '.d', '*.conf')) if os.path.isfile(p)))
val, kb = default, key.encode() + b'='
for s in srcs:
    try: ls = lines_of(s)
    except OSError: continue
    sec = b''
    for ln in ls:
        ln = ln.strip()
        if ln.startswith(b'[') and ln.endswith(b']'): sec = ln; continue
        if sec != b'[Service]' or b'=' not in ln: continue
        k, v = ln.split(b'=', 1); k, v = k.strip(), v.lstrip()
        if k == b'Environment':
            if not v: val = default; continue
            for w in words(v):
                if w.startswith(kb):
                    try: txt = w.decode('utf-8')
                    except UnicodeDecodeError: continue
                    if all(ok_cp(ord(c)) for c in txt): val = txt[len(key)+1:] or default
        elif k == b'EnvironmentFile':
            if not v: efs.clear(); continue
            p = ef_path(v)
            if p: efs.append(p)
for ef in efs:
    if not (os.path.isfile(ef) and os.access(ef, os.R_OK)): continue
    found = None
    for ln in open(ef, encoding='utf-8', errors='replace'):
        ln = ln.rstrip('\r\n').lstrip()
        if not ln or ln.startswith('#'): continue
        ln = re.sub(r'^export\s+', '', ln)
        if ln.startswith(key + '='):
            v = ln[len(key)+1:]
            if len(v) >= 2 and v[0] == v[-1] and v[0] in ('"', "'"): v = v[1:-1]
            found = v
    if found: val = found
sys.stdout.write(val)
PY
  ) || val=$4
  printf -v "$5" '%s' "$val"
}

loopback_http_url() {
  python3 -I - "$1" "$2" <<'PY'
import ipaddress, sys
a, p = sys.argv[1], sys.argv[2]
if a.startswith("0.0.0.0:"): a = "127.0.0.1:" + a[8:]
elif a.startswith("[") and "]:" in a:
    h, port = a[1:].split("]:", 1)
    try:
        if ipaddress.IPv6Address(h).is_unspecified: a = f"[::1]:{port}"
    except ValueError: pass
elif a.startswith(":"): a = "127.0.0.1" + a
elif a.isdigit(): a = "127.0.0.1:" + a
print(f"http://{a}{p}")
PY
}
http_front_answers() {
  local code; code=$(curl --disable --noproxy '*' --silent --output /dev/null --write-out '%{http_code}' --max-time "$2" "$1") || true
  if [ -n "${3-}" ]; then [ "$code" = "$3" ]; else [[ $code =~ ^[1-5][0-9][0-9]$ ]]; fi
}
uds_front_answers() { [ -S "$1" ] && [ ! -L "$1" ] && curl --disable --noproxy '*' --silent --fail --max-time "$3" --unix-socket "$1" -o /dev/null "http://localhost$2"; }
unit_runtime_state() {
  local out line load="" active="" sub="" pid=""
  out=$(systemctl --user show --property=LoadState --property=ActiveState --property=SubState --property=MainPID "$1") || return 1
  while IFS= read -r line; do
    case $line in LoadState=*) load=${line#*=} ;; ActiveState=*) active=${line#*=} ;; SubState=*) sub=${line#*=} ;; MainPID=*) pid=${line#*=} ;; esac
  done <<<"$out"
  printf '%s %s %s %s\n' "${load:-not-found}" "${active:-inactive}" "${sub:-dead}" "${pid:-0}"
}

pid_listens_tcp() {
  python3 -I - "$1" "$2" <<'PY'
import ipaddress, os, struct, sys
pid, addr = int(sys.argv[1]), sys.argv[2]
def to_proc(ip): return "".join(f"{struct.unpack('=I', ip.packed[i:i+4])[0]:08X}" for i in range(0, len(ip.packed), 4))
br = addr.startswith("[") and "]:" in addr
if br: host, ps = addr[1:].split("]:", 1)
elif ":" in addr:
    host, ps = addr.rsplit(":", 1)
    if any(c in host for c in ":[]"): sys.exit(1)
else: host, ps = "", addr
if not ps.isdigit() or not (1 <= int(ps) <= 65535): sys.exit(1)
ph, v6any, v6lo, v4lo = f"{int(ps):04X}", "0"*32, to_proc(ipaddress.IPv6Address("::1")), to_proc(ipaddress.IPv4Address("127.0.0.1"))
try:
    if br:
        ip6 = ipaddress.IPv6Address(host); keys = {f"{to_proc(ip6)}:{ph}"}
        if ip6.ipv4_mapped: keys.add(f"{to_proc(ip6.ipv4_mapped)}:{ph}")
    elif host == "0.0.0.0": keys = {f"00000000:{ph}", f"{v6any}:{ph}"}
    elif host == "": keys = {f"00000000:{ph}", f"{v6any}:{ph}", f"{v4lo}:{ph}"}
    elif host == "localhost": keys = {f"{v4lo}:{ph}", f"{v6lo}:{ph}"}
    else: keys = {f"{to_proc(ipaddress.IPv4Address(host))}:{ph}"}
except ValueError: sys.exit(1)
inodes = set()
try:
    for n in os.listdir(f"/proc/{pid}/fd"):
        try: lk = os.readlink(f"/proc/{pid}/fd/{n}")
        except OSError: continue
        if lk.startswith("socket:[") and lk.endswith("]"): inodes.add(lk[8:-1])
except OSError: sys.exit(1)
if not inodes: sys.exit(1)
for p in ("/proc/net/tcp", "/proc/net/tcp6"):
    if not os.access(p, os.R_OK):
        if p == "/proc/net/tcp": sys.exit(1)
        continue
    with open(p) as f:
        next(f, None)
        for ln in f:
            c = ln.split()
            if len(c) >= 10 and c[3] == "0A" and c[1] in keys and c[9] in inodes: sys.exit(0)
sys.exit(1)
PY
}

pid_listens_uds() {
  [ -S "$2" ] && [ ! -L "$2" ] && command -v python3 >/dev/null 2>&1 || return 1
  python3 -I - "$1" "$2" <<'PY'
import errno, os, re, socket, stat, struct, sys
UNAV = {errno.EPROTONOSUPPORT, errno.EPERM, errno.ENOENT, errno.EAFNOSUPPORT, errno.EACCES, errno.EOPNOTSUPP}
kdev = lambda maj, mn: (maj << 20) | mn
def held_socks(pid):
    out = set()
    for n in os.listdir(f"/proc/{pid}/fd"):
        try: lk = os.readlink(f"/proc/{pid}/fd/{n}")
        except OSError: continue
        if lk.startswith("socket:[") and lk.endswith("]"): out.add(int(lk[8:-1]))
    return out
def mdev(path):
    real, best, blen = os.path.realpath(os.path.dirname(path) or "."), None, -1
    for ln in open("/proc/self/mountinfo"):
        fs = ln.split(); pt = re.sub(r"\\([0-7]{3})", lambda m: chr(int(m.group(1), 8)), fs[4])
        if (real == pt or real.startswith(pt.rstrip("/") + "/")) and len(pt) >= blen: best, blen = fs[2], len(pt)
    if best is None: return None
    maj, mn = best.split(":"); return kdev(int(maj), int(mn))
def by_diag(held, ino, devs):
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW | socket.SOCK_CLOEXEC, 4) as s:
        s.settimeout(2); req = struct.pack("=BBHIIIII", socket.AF_UNIX, 0, 0, 0xFFFFFFFF, 0, 2, 0, 0)
        s.sendto(struct.pack("=IHHII", 16 + len(req), 20, 0x301, 1, 0) + req, (0, 0))
        found = False
        while True:
            data = s.recv(1 << 17)
            if not data: raise ValueError("empty")
            off = 0
            while off + 16 <= len(data):
                ln, kd = struct.unpack_from("=IH", data, off)
                if ln < 16 or off + ln > len(data): raise ValueError("bad")
                if kd == 3: return found
                if kd == 2: e = -struct.unpack_from("=i", data, off + 16)[0]; raise OSError(e, os.strerror(e))
                if kd == 20 and ln >= 32:
                    _, ut, us, _, ui = struct.unpack_from("=BBBBI", data, off + 16); at = off + 32
                    while at + 4 <= off + ln:
                        al, aty = struct.unpack_from("=HH", data, at)
                        if al < 4: break
                        if aty == 1 and al >= 12 and ut == 1 and us == 10 and ui in held:
                            vi, vd = struct.unpack_from("=II", data, at + 4)
                            found = found or (vi == (ino & 0xFFFFFFFF) and vd in devs)
                        at += (al + 3) & ~3
                off += (ln + 3) & ~3
def listens(held):
    with open("/proc/net/unix") as f:
        next(f)
        return any(len(x) >= 7 and x[4] == "0001" and x[5] == "01" and (int(x[3], 16) & 0x10000) and int(x[6]) in held for x in (l.split() for l in f))
def peer(path):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM | socket.SOCK_CLOEXEC) as c:
        c.settimeout(1); c.connect(path); return struct.unpack("=iII", c.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[0]
def main():
    pid, path = int(sys.argv[1]), sys.argv[2]
    st, held = os.lstat(path), held_socks(pid)
    if not stat.S_ISSOCK(st.st_mode) or not held: return 1
    devs = {kdev(os.major(st.st_dev), os.minor(st.st_dev))}
    try:
        d = mdev(path)
        if d is not None: devs.add(d)
    except (OSError, ValueError, IndexError): pass
    try: return 0 if by_diag(held, st.st_ino, devs) else 1
    except OSError as e:
        if e.errno not in UNAV: return 1
    try: return 0 if listens(held) and peer(path) == pid else 1
    except (OSError, ValueError, StopIteration, struct.error): return 1
try: code = main()
except BaseException: code = 1
sys.exit(code)
PY
}

unit_pid_listens() { if [ "$1" = http ]; then pid_listens_tcp "$2" "$3"; else pid_listens_uds "$2" "$3"; fi; }
front_answers() { if [ "$1" = http ]; then http_front_answers "$4" "$6" "$5"; else uds_front_answers "$2" "$3" "$6"; fi; }
wait_for_unit_ready() { # <unit> <timeout> <http|uds> <addr|sock> <path> [<code>]
  local unit=$1 timeout_secs=$2 kind=$3 where=$4 path=$5 code=${6-} probe_max=2 deadline left url=""
  local load active sub pid active2 sub2 pid2
  command -v curl >/dev/null 2>&1 || { printf 'deploy: checking %s needs curl\n' "$unit" >&2; return 1; }
  [ "$kind" = uds ] || url=$(loopback_http_url "$where" "$path")
  deadline=$((SECONDS + timeout_secs))
  while :; do
    read -r load active sub pid <<<"$(unit_runtime_state "$unit")" || return 1
    [ -n "$load" ] || return 1
    case "$load $active" in "not-found "* | "masked "* | *" failed" | *" inactive" | *" deactivating")
      printf 'deploy: %s is %s (%s), not serving\n' "$unit" "$active" "$load" >&2; return 1 ;;
    esac
    if [ "$active $sub" = "active running" ] && [[ $pid =~ ^[1-9][0-9]*$ ]] && unit_pid_listens "$kind" "$pid" "$where"; then
      left=$((deadline - SECONDS)); [ "$left" -le "$probe_max" ] || left=$probe_max
      if [ "$left" -gt 0 ] && front_answers "$kind" "$where" "$path" "$url" "$code" "$left"; then
        read -r _ active2 sub2 pid2 <<<"$(unit_runtime_state "$unit")" || return 1
        if [ "$active2 $sub2 $pid2" = "active running $pid" ] && unit_pid_listens "$kind" "$pid" "$where"; then
          say "$unit serves at $where (main process $pid)"; return 0
        fi
      fi
    fi
    [ "$((deadline - SECONDS))" -gt 0 ] || { printf 'deploy: %s did not serve at %s within %ss\n' "$unit" "$where" "$timeout_secs" >&2; return 1; }
    sleep 0.2
  done
}
wait_for_unit_http_ready() { wait_for_unit_ready "$1" "$4" http "$2" "$3" "${5-}"; }
wait_for_unit_uds_ready() { wait_for_unit_ready "$1" "$4" uds "$2" "$3"; }

unit_state() {
  local load active
  load=$(systemctl --user show --property=LoadState --value "$1") || return 1
  active=$(systemctl --user show --property=ActiveState --value "$1") || return 1
  printf '%s %s\n' "${load:-not-found}" "${active:-inactive}"
}
unit_running() { local s; s=$(unit_state "$1") || return 0; case $s in *" inactive" | *" failed") return 1 ;; *) return 0 ;; esac; }
stop_together() {
  local unit state units=() absent=() masked=()
  for unit in "$@"; do
    if ! state=$(unit_state "$unit"); then units+=("$unit"); continue; fi
    case $state in "not-found inactive"|"not-found failed") absent+=("$unit") ;; "masked inactive"|"masked failed") masked+=("$unit") ;; *) units+=("$unit") ;; esac
  done
  [ "${#absent[@]}" -eq 0 ] || say "not installed: ${absent[*]}"
  [ "${#masked[@]}" -eq 0 ] || say "masked and inactive: ${masked[*]}"
  [ "${#units[@]}" -gt 0 ] || return 0
  say "stopping ${units[*]}"; systemctl --user stop "${units[@]}"
}
restart_if_installed() {
  local state; state=$(unit_state "$1") || return
  case $state in "not-found inactive"|"not-found failed"|"masked "*) say "$1 not restarted ($state)"; return 0 ;; esac
  say "restarting $1"; systemctl --user restart "$1"
}

phase2_rollback_marker() { printf '%s/phase2-rollback.pending\n' "$live"; }
write_phase2_rollback_marker() { local m; m=$(phase2_rollback_marker); mkdir -p "$live" && : >"$m" && say "phase2 rollback pending ($m)"; }

phase2_stopped=0
stop_phase2_units_if_active() {
  local u; phase2_stopped=0
  [ ! -f "$(phase2_rollback_marker)" ] || phase2_stopped=1
  for u in spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service spawn-node-gw.service spawn-node-out.service spawn-core.socket spawn-core.service; do
    ! unit_running "$u" || phase2_stopped=1
  done
  [ "$phase2_stopped" = 0 ] || write_phase2_rollback_marker || return
  stop_together spawn-node-edge.path spawn-node-edge.socket spawn-node-edge.service || return
  for u in spawn-node-gw.service spawn-node-out.service; do
    ! unit_running "$u" || { say "stopping Phase 2 unit $u"; systemctl --user stop "$u" || return; }
  done
  stop_together spawn-core.socket spawn-core.service
}

restart_legacy_front_if_installed() {
  local unit=$1 rc=0 addr=""
  systemctl --user restart "$unit" || rc=$?
  case $rc in
    0) say "restarted legacy $unit"; read_unit_env_setting "$unit" "$2" "$3" "$4" addr; wait_for_unit_http_ready "$unit" "$addr" "$5" "$core_sock_timeout_secs" "${6-}" ;;
    5) say "legacy $unit not installed (skipped)" ;;
    *) return "$rc" ;;
  esac
}
restart_legacy_rollback_units() {
  local serve_addr
  read_unit_env_setting spawn-serve.service "$live/spawn.env" SPAWN_SERVE_ADDRESS 127.0.0.1:8787 serve_addr
  wait_for_unit_http_ready spawn-serve.service "$serve_addr" / "$core_sock_timeout_secs" || return
  restart_legacy_front_if_installed spawn-node-gateway.service "$HOME/.config/spawn/node-gateway.env" SPAWN_NODE_GATEWAY_LISTEN 127.0.0.1:18096 / || return
  restart_legacy_front_if_installed spawn-jev-relay.service "" JEV_RELAY_ADDRESS 127.0.0.1:8790 /healthz 200 || return
  restart_if_installed spawn-node-gateway.path && restart_if_installed spawn-jev-relay.path
}
restart_legacy() {
  stop_phase2_units_if_active || return
  systemctl --user restart spawn-loop spawn-integrate spawn-serve || return
  if [ "$phase2_stopped" = 1 ]; then restart_legacy_rollback_units && rm -f "$(phase2_rollback_marker)"; fi
}
restart_go_uds() {
  local runtime_dir=${XDG_RUNTIME_DIR:-/run/user/$(id -u)} core_sock out_sock edge_addr gw_addr
  sync_node_edge_env || return
  core_sock=${SPAWN_CORE_SOCK:-$runtime_dir/spawn/core.sock} out_sock=$runtime_dir/spawn/out.sock
  say "phase2 cutover: starting spawn-core.service (core.sock=$core_sock, timeout=${core_sock_timeout_secs}s)"
  systemctl --user restart spawn-core.service || return
  if ! wait_for_unit_uds_ready spawn-core.service "$core_sock" /ipc/v1/hello "$core_sock_timeout_secs"; then
    if [ "${stopped-0}" = 1 ]; then systemctl --user restart spawn-loop spawn-integrate || true; stopped=0; fi
    die "phase2 cutover aborted: spawn-core did not answer on $core_sock within ${core_sock_timeout_secs}s; legacy units untouched"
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
  wait_for_unit_uds_ready spawn-core.service "$core_sock" /ipc/v1/hello "$core_sock_timeout_secs" &&
    wait_for_unit_http_ready spawn-node-edge.service "$edge_addr" / "$core_sock_timeout_secs" &&
    wait_for_unit_http_ready spawn-node-gw.service "$gw_addr" / "$core_sock_timeout_secs" &&
    wait_for_unit_uds_ready spawn-node-out.service "$out_sock" /out/v1/health "$core_sock_timeout_secs" &&
    rm -f "$(phase2_rollback_marker)"
}
restart() { case $edge_mode in legacy) restart_legacy ;; go-uds) restart_go_uds ;; *) die "invalid SPAWN_DEPLOY_EDGE_MODE '$edge_mode'" ;; esac; }
sync_units_for_deploy() { SPAWN_DEPLOY_EDGE_MODE="$edge_mode" bash "$repo/deploy/sync-units.sh" --apply "$1"; }

validate_edge_mode
if [ "${1-}" = --check-phase2-cutover ]; then
  shift; [ $# -le 1 ] || die "usage: deploy/deploy.sh --check-phase2-cutover [<units-dir>]"
  check_phase2_cutover "${1-}" || exit 1; exit 0
fi
if [ "${BASH_SOURCE[0]}" != "$0" ]; then return 0; fi

[[ $drain_secs =~ ^[1-9][0-9]*$ ]] && [ "${#drain_secs}" -le 5 ] && [ "$drain_secs" -le 86400 ] ||
  die_hold "SPAWN_DEPLOY_DRAIN_SECS must be 1..86400, not '$drain_secs'"
[[ $mirror_secs =~ ^[1-9][0-9]?$ ]] && [ "$mirror_secs" -le 60 ] ||
  die_hold "SPAWN_DEPLOY_MIRROR_SECS must be 1..60, not '$mirror_secs'"

[ -d "$live" ] || die "no live directory $live"
exec 9>>"$live/deploy.lock"
flock -n 9 || die "another deploy holds $live/deploy.lock"
locked=1 last_error=""
die() { last_error=$*; echo "$PROG: error: $*" >&2; exit 1; }

check_env_file() {
  local file=$1 line number=0 name value why=""
  [ -f "$file" ] || die_hold "no $file"
  while IFS= read -r line || [ -n "$line" ]; do
    number=$((number + 1)); why=""
    if [[ $line == *$'\r' ]]; then why="CRLF line ending (use LF)"
    elif [[ $line =~ ^[[:space:]]*$ ]]; then continue
    elif [[ $line =~ ^[[:space:]]*# ]]; then [[ $line == *\\ ]] && why="# comment ending in backslash" || continue
    elif [[ $line =~ ^[[:space:]]*export[[:space:]] ]]; then why="leading 'export ' not supported by systemd EnvironmentFile"
    elif [[ $line =~ ^[A-Za-z_][A-Za-z0-9_]*= ]]; then
      name=${line%%=*} value=${line#"$name="}
      if [[ -z $value ]]; then continue
      elif [[ $value == \'* ]]; then [[ $value =~ ^\'[^\']*\'$ ]] && continue || why="unclosed single quote"
      elif [[ $value == \"* ]]; then [[ $value =~ ^\"[^\"\$\`\\]*\"$ ]] && continue || why="double quote contains \$, \`, \" or \\"
      elif [[ $value == *[[:space:]\$\`\;\&\|\(\)\<\>\"\'\\~]* ]]; then why="unquoted special character/whitespace"
      else continue; fi
    else why="not NAME=value, # comment, or blank line"; fi
    die_hold "$file:$number: $why"
  done <"$file"
}
check_env_file "$live/spawn.env"

release_hold() {
  local released hold
  if released=$(set -a && . "$live/spawn.env" && set +a && "$live/bin/spawn" mission release --source "$missions" 2>&1); then
    hold=$(printf '%s' "$released" | jq -r '.released // empty' 2>/dev/null) || hold=""
    [ -z "$hold" ] || say "released hold $hold on $missions (waiting: $(printf '%s' "$released" | jq -c '.waiting' 2>/dev/null || echo '?'))"
  else
    printf 'deploy: could not release hold on %s (%s)\n' "$missions" "$(printf '%s' "$released" | head -c 300 | tr '\n' ' ')" >&2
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
    0) say "published main $head to mirror $shown" ;;
    124 | 137) printf 'deploy: mirror %s timed out after %ss; deploy is live\n' "$shown" "$mirror_secs" >&2 ;;
    *)
      if [[ $out == *"[rejected]"* ]]; then
        left=$((mirror_secs - (SECONDS - start)))
        [ "$left" -ge 1 ] && theirs=$(GIT_TERMINAL_PROMPT=0 timeout --kill-after=5 "$left" git --git-dir="$missions" ls-remote "$mirror" refs/heads/main 2>/dev/null </dev/null | cut -f1) || theirs=""
        printf 'deploy: mirror %s refused %s (its main is %s); never forced, deploy is live\n' "$shown" "$head" "${theirs:-unknown}" >&2
      else
        printf 'deploy: mirror %s push failed (exit %s: %s); deploy is live\n' "$shown" "$code" "$(printf '%s' "${out//"$mirror"/$shown}" | head -c 300 | tr '\n' ' ')" >&2
      fi ;;
  esac
  return 0
}

export_dir=${TMPDIR:-/tmp}/spawn-deploy-export-$(id -u)
stopped=0 completing_at_start=0 controller_activated=0 cutover_dir=""
on_exit() {
  local status=$?
  rm_tree "$export_dir" "$live/bin/spawn.staged" "$live/bin/spawn-hc.staged" "$live/bin/spawn-node-gateway.staged" "$live/web.staged"
  [ -z "${cutover_dir-}" ] || rm_tree "$cutover_dir"
  [ "$controller_activated" = 1 ] || [ -z "${controller_dir-}" ] || rm -f -- "$(dirname "$controller_dir")/.pins/$(basename "$controller_dir").$$" 2>/dev/null || true
  if [ "$status" -ne 0 ] && [ "$stopped" = 1 ]; then
    printf "deploy: failed (exit %s); restarting services\n" "$status" >&2
    [ "$completing_at_start" = 1 ] || (complete_pending) || printf "deploy: pending deploy incomplete: %s\n" "$pending" >&2
    if [ "$edge_mode" = go-uds ]; then systemctl --user restart spawn-loop spawn-integrate || true
    else restart || true; fi
  fi
  release_hold; record_finished "$status"
  [ "$status" -ne 0 ] || publish_mirror || true
}
record_finished() {
  [ "${locked-}" = 1 ] || return 0
  local ok=true reason="" commit out
  commit=${head:-$(git rev-parse HEAD 2>/dev/null)} || commit=""
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || return 0
  if [ "$1" -ne 0 ]; then
    ok=false
    reason=$(printf '%s' "${last_error:-exit $1}" | sed -E 's#[A-Za-z][A-Za-z0-9+.-]*://[^[:space:]]*#<url>#g' | head -c 500)
  fi
  out=$(set -a && . "$live/spawn.env" && set +a && "$live/bin/spawn" mission deployed --head "$commit" --ok "$ok" \
    --by "$([ -n "${on_main-}" ] && echo landing || echo owner)" --reason "$reason" 2>&1) ||
    printf 'deploy: could not record deploy finish (%s)\n' "$(printf '%s' "$out" | head -c 300 | tr '\n' ' ')" >&2
  return 0
}
trap on_exit EXIT

landed="" on_main=""
[ "${1-}" = --landed ] && { landed=1; shift; }
[ "${1-}" = --main ] && [ $# -eq 1 ] && { on_main=1; shift; set -- /dev/null; }
[ $# -eq 1 ] || die "usage: deploy/deploy.sh <verdict-file> | --landed <outcome-file> | --main"
verdict_file=$1
[ -n "$on_main" ] || [ -f "$verdict_file" ] || die "no ${landed:+outcome}${landed:-verdict} file $verdict_file"
field() { jq -er --arg name "$1" '.[$name] // empty | strings' "$verdict_file"; }
outcome_field() { jq -er --arg name "$1" '.outcome[$name] // empty | strings' "$verdict_file"; }

mkdir -p "$target"
for dir in "${TMPDIR:-/tmp}" "$target"; do
  free=$(df -P -BG "$dir" | awk 'NR == 2 { sub("G", "", $4); print $4 }')
  [ "$free" -ge "$min_free_gb" ] || die "$dir has ${free} GB free, the deploy needs $min_free_gb (SPAWN_DEPLOY_MIN_FREE_GB)"
done

mirror_env=${SPAWN_DEPLOY_MIRROR+set} mirror=${SPAWN_DEPLOY_MIRROR-}
edge_mode_env=${SPAWN_DEPLOY_EDGE_MODE+set} edge_mode=${SPAWN_DEPLOY_EDGE_MODE:-legacy}
set -a; # shellcheck disable=SC1091
. "$live/spawn.env"; set +a
[ -n "$mirror_env" ] || mirror=${SPAWN_DEPLOY_MIRROR-}
[ -n "$edge_mode_env" ] || edge_mode=${SPAWN_DEPLOY_EDGE_MODE:-legacy}
validate_edge_mode
[ "$edge_mode" != go-uds ] || check_phase2_cutover "${SPAWN_DEPLOY_UNITS_DIR:-$repo/deploy/systemd}" ||
  die "phase2 cutover precheck failed before backup; nothing deployed"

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
  case $mirror in -*) die "SPAWN_DEPLOY_MIRROR must not start with '-'" ;; esac
  ! mirror_credential "$mirror" || die "SPAWN_DEPLOY_MIRROR carries a credential in the URL (not printed)"
  mirror_urls=$(git --git-dir="$missions" remote get-url --push --all -- "$mirror" 2>/dev/null) ||
    mirror_urls=$(git --git-dir="$missions" config --get-regexp '^url\..*\.(pushinsteadof|insteadof)$' 2>/dev/null |
      while read -r mk mp; do mk=${mk#url.}; case $mirror in "$mp"*) printf '%s\n' "${mk%.*}${mirror#"$mp"}" ;; esac; done) || mirror_urls=""
  while IFS= read -r mu; do ! mirror_credential "$mu" || die "mirror $mirror resolves to a credential-bearing URL (not printed)"; done <<<"$mirror_urls"
fi

units_supported() { LC_ALL=C grep -aqF 'gates run in systemd user units (spawn-gate-*)' "$live/bin/spawn" 2>/dev/null; }
drain_supported() { LC_ALL=C grep -aqE 'usage: spawn integrate [][a-z<> |-]*--drain' "$live/bin/spawn" 2>/dev/null; }

stop_integrator() {
  local code=0
  if ! systemctl --user is-active --quiet spawn-integrate; then :
  elif units_supported; then say "stopping spawn-integrate (unit-isolated gates keep running)"
  elif [ "${1-}" = now ]; then say "stopping spawn-integrate without drain"
  elif drain_supported; then
    say "draining spawn-integrate (up to ${drain_secs}s)"
    timeout --kill-after=30 "$drain_secs" "$live/bin/spawn" integrate --drain 2>&1 | sed 's/^/deploy:   /' || code=$?
    [ "$code" -eq 0 ] && say "drained cleanly" || say "drain exited $code; stopping spawn-integrate"
  else say "installed binary has no --drain; stopping spawn-integrate"; fi
  systemctl --user stop spawn-integrate
}

complete_pending() {
  [ -f "$pending" ] || return 0
  local from to main moved
  read -r from to <"$pending" || true
  [[ $from =~ ^[0-9a-f]{40}$ && $to =~ ^[0-9a-f]{40}$ ]] || die "$pending does not hold two commits"
  main=$(git --git-dir="$missions" rev-parse main)
  if [ "$main" = "$to" ]; then
    moved=$("$live/bin/spawn" mission moved --source "$missions" --from "$from" --to "$to") || die "spawn mission moved failed"
    rm -f "$pending"; say "completed pending deploy $from -> $to ($(printf '%s' "$moved" | jq -r '.missions') mission(s))"
  elif [ "$main" = "$from" ]; then rm -f "$pending"; say "dropped unapplied pending deploy of $to"
  else die "pending deploy $from -> $to disagrees with missions main $main"; fi
}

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

remote_main_holds() {
  local status=2 found=0
  cutover_dir=$(mktemp -d "${TMPDIR:-/tmp}/spawn-cutover.XXXXXX") || return 2
  if git init -q --bare "$cutover_dir/main.git" &&
    { git -C "$cutover_dir/main.git" fetch -q --no-tags --filter=blob:none -- "$1" refs/heads/main 2>/dev/null </dev/null ||
      git -C "$cutover_dir/main.git" fetch -q --no-tags -- "$1" refs/heads/main </dev/null; } &&
    git -C "$cutover_dir/main.git" rev-list FETCH_HEAD >"$cutover_dir/history"; then
    grep -Fxq -- "$2" "$cutover_dir/history" || found=$?
    case $found in 0) status=0 ;; 1) status=1 ;; esac
  fi
  rm_tree "$cutover_dir"; cutover_dir=""; return "$status"
}

check_landing_cutover() {
  local rows task source candidate main held
  rows=$(with_db "$SPAWN_DATABASE_URL" env PGOPTIONS='-c default_transaction_read_only=on' psql -XAtq -v ON_ERROR_STOP=1 -F $'\t' -c "$landing_cutover_sql") ||
    die "could not read landing tasks for cutover (#363)"
  while IFS=$'\t' read -r task source candidate; do
    [ -n "$task" ] || continue
    main=$(git ls-remote --heads -- "$source" refs/heads/main | awk -F '\t' '$2 == "refs/heads/main" { print $1 }') || die "cannot read main of $source for task $task"
    held=1
    if [ "$main" = "$candidate" ]; then held=0
    elif [ -n "$main" ] && [ -d "$source" ]; then held=0; git --git-dir="$source" merge-base --is-ancestor "$candidate" "$main" 2>/dev/null || held=$?
    elif [ -n "$main" ]; then held=0; remote_main_holds "$source" "$candidate" || held=$?; [ "$held" -ne 2 ] || die "cannot fetch $source for task $task"; fi
    [ "$held" -ne 0 ] || die "task $task is landing on $source with candidate $candidate already on main (pre-#363); let running binary record it first"
  done <<<"$rows"
}

gateway_changed=0
install_staged_bin() {
  local p=$live/bin/$1
  if [ -f "$p" ] && cmp -s "$p.staged" "$p"; then rm -f "$p.staged"; return 0; fi
  [ ! -f "$p" ] || cp "$p" "$p.prev"
  mv "$p.staged" "$p"
  [ "${2-}" != gw ] || gateway_changed=1
}
install_build() {
  install_staged_bin spawn; install_staged_bin spawn-hc; install_staged_bin spawn-node-gateway gw
  if [ -d "$live/web" ] && diff -rq "$live/web.staged" "$live/web" >/dev/null; then rm_tree "$live/web.staged"
  else rm_tree "$live/web.prev"; [ ! -d "$live/web" ] || mv "$live/web" "$live/web.prev"; mv "$live/web.staged" "$live/web"; fi
  say "installed $("$live/bin/spawn" version 2>/dev/null || echo "$head") and the UI"
}

if [ -f "$pending" ]; then
  say "completing pending deploy ($(cat "$pending"))"
  stopped=1 completing_at_start=1; stop_integrator now; complete_pending; systemctl --user start spawn-integrate; stopped=0 completing_at_start=0
fi

[ -z "$(git status --porcelain --untracked-files=no)" ] || die "tree has uncommitted changes"
head=$(git rev-parse HEAD) old=$(git --git-dir="$missions" rev-parse main)
if [ -n "$on_main" ]; then
  [ "$old" = "$head" ] || die "missions main is $old, not HEAD $head"
  main_landing=$(set -a && . "$live/spawn.env" && set +a && "$live/bin/spawn" mission landing --source "$missions") || die "could not read main's landing"
  [ "$(printf '%s' "$main_landing" | jq -r '.main')" = "$head" ] || die "missions main moved; deploy again"
  landing_record=$(printf '%s' "$main_landing" | jq -r '.landing.record // empty')
  [ -n "$landing_record" ] || die "no gate-accepted landing of $head on $missions in store"
  say "HEAD $head is main ($landing_record)"
elif [ -n "$landed" ]; then
  [ "$(field state)" = applied ] && [ "$(outcome_field type)" = source.moved ] && [ "$(outcome_field verdict)" = accepted ] ||
    die "$verdict_file is not an applied gate-accepted source.moved outcome"
  [ "$(readlink -f "$(outcome_field source)")" = "$(readlink -f "$missions")" ] || die "outcome source mismatch"
  [ "$(outcome_field to)" = "$head" ] && [ "$old" = "$head" ] || die "outcome commit/main disagrees with HEAD $head"
  say "HEAD $head landed by owner gated push"
else
  verdict=$(field verdict) || die "$verdict_file holds no verdict"
  candidate=$(field candidate) || die "$verdict_file names no candidate"
  base=$(field base) || die "$verdict_file names no base"
  [ "$verdict" = accepted ] && [ "$candidate" = "$head" ] && [ "$base" = "$old" ] ||
    die "verdict mismatch (verdict=$verdict candidate=$candidate base=$base head=$head main=$old)"
fi
git cat-file -e "$old^{commit}" 2>/dev/null || git fetch -q "$missions" main
git merge-base --is-ancestor "$old" "$head" || die "HEAD does not contain missions main $old"
tracked_modules=$(git ls-tree -r --name-only "$head" | grep -E '(^|/)node_modules/' | head -n 3) || true
[ -z "$tracked_modules" ] || die "HEAD tracks node_modules/: $(printf '%s' "$tracked_modules" | tr '\n' ' ')"

mkdir -p -m 700 "$live/backups"
dump=$live/backups/spawn-$(date +%Y%m%d-%H%M%S).dump
(umask 077; with_db "$SPAWN_DATABASE_URL" pg_dump -Fc -f "$dump")
chmod 0600 "$dump"
say "backup $dump ($(stat -c %s "$dump") bytes)"

rm_tree "$export_dir"; mkdir -m 700 "$export_dir"
git archive "$head" | tar -x -m -C "$export_dir"
node_modules=$(readlink -f "$repo/web/node_modules") && [ -d "$node_modules" ] || die "no web/node_modules in $repo"
ln -s "$node_modules" "$export_dir/web/node_modules"
sandbox_rw "$export_dir" "$target"; sandbox_ro "$node_modules"
sandbox_env CARGO_TARGET_DIR "$target"; sandbox_env SPAWN_BUILD_SHA "$(git rev-parse --short=12 "$head")"
say "fetching crates (cargo fetch --locked in sandbox)"
sandbox_fetch "$export_dir" cargo fetch --locked --manifest-path "$export_dir/Cargo.toml" -q
sandbox_run "$export_dir" cargo build --release -q
sandbox_run "$export_dir/web" sh -c 'node --test test/liveTopics.test.ts && ./node_modules/.bin/tsc --noEmit && ./node_modules/.bin/vite build --config vite.config.ts --configLoader runner --logLevel warn --outDir "$1" --emptyOutDir' sh "$export_dir/web-dist"
cp "$target/release/spawn" "$live/bin/spawn.staged"
cp "$target/release/spawn-hc" "$live/bin/spawn-hc.staged"
cp "$target/release/spawn-node-gateway" "$live/bin/spawn-node-gateway.staged"

# Stage and re-verify all 3 pinned spawn-gate slots (tested literally by deploy/test-deploy.sh).
gate_stage_dir=$export_dir/.gate-stage; mkdir -m 0700 "$gate_stage_dir"
gate_fetcher=$repo/scripts/rsi/gate-fetch.sh
gate_staged=$gate_stage_dir/spawn-gate
gate_bin=$(clean_env "$gate_fetcher" --install-to spawn-gate "$gate_staged") || die "failed to stage spawn-gate"
[ "$gate_bin" = "$gate_staged" ] && clean_env "$gate_fetcher" --verify-file spawn-gate "$gate_staged" || die "staged spawn-gate failed verification"
gate_x86_staged=$gate_stage_dir/spawn-gate-linux-x86_64
gate_x86_bin=$(clean_env "$gate_fetcher" --platform linux-x86_64 --install-to spawn-gate "$gate_x86_staged") || die "failed to stage linux-x86_64 spawn-gate"
[ "$gate_x86_bin" = "$gate_x86_staged" ] && clean_env "$gate_fetcher" --platform linux-x86_64 --verify-file spawn-gate "$gate_x86_staged" || die "staged linux-x86_64 spawn-gate failed verification"
gate_arm_staged=$gate_stage_dir/spawn-gate-linux-aarch64
gate_arm_bin=$(clean_env "$gate_fetcher" --platform linux-aarch64 --install-to spawn-gate "$gate_arm_staged") || die "failed to stage linux-aarch64 spawn-gate"
[ "$gate_arm_bin" = "$gate_arm_staged" ] && clean_env "$gate_fetcher" --platform linux-aarch64 --verify-file spawn-gate "$gate_arm_staged" || die "staged linux-aarch64 spawn-gate failed verification"

controller_dir=$(SPAWN_BIN=$live/bin/spawn.staged SPAWN_CONTROLLER_PIN_PID=$$ bash "$repo/deploy/controller.sh" build spawn \
  "$(git rev-parse --absolute-git-dir)" "$head" "$node_modules" "$gate_bin" \
  --gate-linux-x86_64 "$gate_x86_staged" --gate-linux-aarch64 "$gate_arm_staged")
[ -n "$controller_dir" ] && [ -f "$controller_dir/.controller" ] || die "controller build failed"
rm_tree "$live/web.staged"; cp -r "$export_dir/web-dist" "$live/web.staged"

stopped=1; stop_integrator
[ "$(git --git-dir="$missions" rev-parse main)" = "$old" ] || die "missions main moved during deploy"
"$live/bin/spawn.staged" init-db >/dev/null
check_landing_cutover
install_build
SPAWN_BIN=$live/bin/spawn SPAWN_CONTROLLER_PIN_PID=$$ bash "$repo/deploy/controller.sh" activate spawn "$controller_dir"
controller_activated=1
if [ "$old" != "$head" ]; then
  printf '%s %s\n' "$old" "$head" >"$pending.tmp" && mv "$pending.tmp" "$pending"
  git push -q "$missions" "$head:refs/heads/main"
  moved=$("$live/bin/spawn" mission moved --source "$missions" --from "$old" --to "$head")
  rm -f "$pending"; say "main $old -> $head ($(printf '%s' "$moved" | jq -r '.missions') mission(s))"
fi

[ "$edge_mode" != go-uds ] || check_phase2_cutover "$live/controllers/spawn/deploy/systemd" || die "deployed Phase 2 units failed cutover precheck"
units_status=0
units_out=$(SPAWN_DEPLOY_EDGE_MODE="$edge_mode" bash "$repo/deploy/sync-units.sh" --apply "$live/controllers/spawn/deploy/systemd") || units_status=$?
[ -z "$units_out" ] || printf '%s\n' "$units_out" | sed 's/^/deploy: /'
[ "$units_status" = 0 ] || die "systemd units failed sync; run deploy/sync-units.sh --check"
restart
stopped=0
say "restarted; live at $head"

warm_base_cache() {
  local pid controller log assignment name keep=() host_jobs="" slots_dir
  controller=$(readlink -f "$live/controllers/spawn") && [ -f "$controller/scripts/rsi/gate.sh" ] || { say "base cache: no controller"; return 0; }
  pid=$(systemctl --user show -p MainPID --value spawn-integrate 2>/dev/null) || pid=""
  [[ $pid =~ ^[1-9][0-9]*$ ]] || { say "base cache: spawn-integrate not running"; return 0; }
  local env_file=${SPAWN_GATE_ENV_FILE:-$HOME/.config/spawn/gate-env} first="" waited=0
  while :; do
    first=""; [ -r "$env_file" ] && IFS= read -r -d '' first <"$env_file" || true
    [ "$first" != "SPAWN_INTEGRATE_PID=$pid" ] || break
    [ "$waited" -lt 30 ] || { say "base cache: $env_file not updated for pid $pid"; return 0; }
    sleep 1; waited=$((waited + 1))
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
    [ -n "$test_server" ] && [ "$test_server" != "$owner_server" ] && keep+=("SPAWN_TEST_DATABASE_URL=$test_url")
  fi
  for assignment in "${keep[@]}"; do case $assignment in SPAWN_GATE_HOST_JOBS=*) host_jobs=${assignment#*=} ;; esac; done
  if [[ $host_jobs =~ ^[1-9][0-9]*$ ]]; then
    slots_dir=$home/.cache/spawn/gate-slots
    mkdir -p "$slots_dir" && chmod 700 "$slots_dir" 2>/dev/null && printf '%s\n' "$host_jobs" >"$slots_dir/host_jobs.new" &&
      mv -f "$slots_dir/host_jobs.new" "$slots_dir/host_jobs" && say "host scenario slots: $host_jobs" || true
  fi
  mkdir -p "$live/gate-warm"
  find "$live/gate-warm" -maxdepth 1 -name '*.log' -type f -mtime +7 -delete 2>/dev/null || true
  log=$live/gate-warm/$head.log
  local unit=spawn-warm-base-${head:0:12}-$$ assignments=$live/gate-warm/$head.$$.env
  if detach_assignments "$assignments" "${keep[@]}" &&
    echo "deploy: base-only gate of $head, started $(date -Is) as $unit" >>"$log" &&
    detach_start "$unit" "$log" "$assignments" sh "$controller/scripts/rsi/gate.sh" --base-only "$missions" "$head" "$controller/rsi/scenarios"; then
    rm -f "$assignments"; say "base cache: warming $head as $unit (log $log)"; return 0
  fi
  rm -f "$assignments"
  (
    exec 8>&- 9>&- </dev/null >>"$log" 2>&1
    local fd; for fd in /proc/"$BASHPID"/fd/*; do fd=${fd##*/}; case $fd in 0|1|2|255) ;; *) exec {fd}>&- 2>/dev/null || true ;; esac; done
    for name in $(compgen -e); do unset "$name" 2>/dev/null || true; done
    for assignment in "${keep[@]}"; do export "$assignment"; done
    echo "deploy: base-only gate of $head, started $(date -Is)"
    exec setsid sh "$controller/scripts/rsi/gate.sh" --base-only "$missions" "$head" "$controller/rsi/scenarios"
  ) &
  say "base cache: warming $head in background (pid $!, log $log)"
}
warm_base_cache || say "base cache: not warmed"

install_if_changed() { cmp -s "$2" "$3" || { install -m "$1" "$2" "$3"; say "installed $4"; }; }
install_if_changed 644 "$export_dir/scripts/storage-extents.py" "$live/bin/storage-extents.py" storage-extents.py
collector=$export_dir/scripts/redact/secret-values.py emitter=$export_dir/scripts/redact/emit-locations.py
if [ -f "$collector" ]; then
  install_if_changed 644 "$collector" "$live/bin/secret-values.py" secret-values.py
  [ ! -f "$emitter" ] || install_if_changed 755 "$emitter" "$live/bin/emit-locations.py" emit-locations.py
  python3 -I -B -c 'import ast, sys; [ast.parse(open(p, "rb").read(), filename=p) for p in sys.argv[1:]]' \
    "$live/bin/secret-values.py" "$live/bin/emit-locations.py" >/dev/null 2>&1 || die "installed redact scripts failed python3 syntax check"
  scanner_dir=${SPAWN_DEPLOY_SCANNER_DIR-/var/tmp/spawn}
  if [ -f "$scanner_dir/secret-values.py" ] && ! cmp -s "$collector" "$scanner_dir/secret-values.py"; then
    install -m 600 "$collector" "$scanner_dir/.secret-values.py.new" && mv -f "$scanner_dir/.secret-values.py.new" "$scanner_dir/secret-values.py" &&
      say "installed secret-values.py in $scanner_dir" || say "push scan secret-values.py in $scanner_dir not replaced"
  fi
  redact_dir=${SPAWN_DEPLOY_REDACT_DIR-/usr/local/lib/spawn/redact}
  for pair in "644:$collector:secret-values.py" "755:$emitter:emit-locations.py"; do
    IFS=: read -r rmode rsrc rname <<<"$pair"
    [ -f "$rsrc" ] || continue
    if [ -f "$redact_dir/$rname" ] && ! cmp -s "$rsrc" "$redact_dir/$rname"; then
      say "$redact_dir/$rname differs; as root: install -m $rmode $live/bin/$rname $redact_dir/$rname"
    elif [ "$rname" = emit-locations.py ] && [ ! -f "$redact_dir/$rname" ] && [ -d "$redact_dir" ]; then
      say "$redact_dir/$rname missing; as root: install -m 755 $live/bin/$rname $redact_dir/$rname"
    fi
  done
fi

relays_failed=0
try_restart_unit() {
  local rc=0; systemctl --user try-restart "$1" || rc=$?
  case $rc in
    0) say "installed $2${3-}" ;;
    5) say "installed $2 ($1 not installed)" ;;
    *) printf 'deploy: installed %s, but restarting %s failed (exit %s)\n' "$2" "$1" "$rc" >&2; relays_failed=1 ;;
  esac
}
for relay in jev-relay model-relay; do
  [ "$edge_mode" = go-uds ] && [ "$relay" = jev-relay ] && continue
  what=$relay.py
  if cmp -s "$export_dir/scripts/$relay.py" "$live/bin/$relay.py"; then
    grep -qxF "units: installed spawn-$relay.service" <<<"$units_out" || continue
    what="its unit spawn-$relay.service"
  else
    install -m 755 "$export_dir/scripts/$relay.py" "$live/bin/$relay.py"
  fi
  try_restart_unit "spawn-$relay" "$what"
done
gw_what=""
if [ "$edge_mode" = legacy ]; then
  if [ "$gateway_changed" = 1 ]; then gw_what=spawn-node-gateway
  elif grep -qxF "units: installed spawn-node-gateway.service" <<<"$units_out"; then gw_what="its unit spawn-node-gateway.service"; fi
fi
[ -z "$gw_what" ] || try_restart_unit spawn-node-gateway "$gw_what" " (spawn-node-gateway restarted)"
[ "$relays_failed" = 0 ] || die "deploy is live at $head, but a relay or node gateway failed to restart"
