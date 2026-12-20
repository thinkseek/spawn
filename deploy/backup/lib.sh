# shellcheck shell=bash
# Shared helpers for deploy/deploy.sh, deploy/hold.sh, and deploy/backup tests.

die() { echo "$PROG: error: $*" >&2; exit 1; }
log() { echo "$PROG: $*"; }
warn() { echo "$PROG: warning: $*" >&2; }

rm_tree() {
  python3 -I -c 'import os, shutil, sys
for p in sys.argv[1:]:
    if os.path.isdir(p) and not os.path.islink(p): shutil.rmtree(p, ignore_errors=True)
    elif os.path.lexists(p):
        try: os.unlink(p)
        except OSError: pass' "$@" 2>/dev/null || true
}

need_tools() {
  local t
  for t in "$@"; do command -v "$t" >/dev/null 2>&1 || die "required tool not found: $t"; done
}

pct_decode() {
  local s=$1 out="" ch
  while [[ $s =~ ^([^%]*)%(.*)$ ]]; do
    out+=${BASH_REMATCH[1]}
    s=${BASH_REMATCH[2]}
    if [[ $s =~ ^([0-9A-Fa-f]{2})(.*)$ ]]; then
      printf -v ch '%b' "\\x${BASH_REMATCH[1]}"
      out+=$ch
      s=${BASH_REMATCH[2]}
    else
      out+=%
    fi
  done
  printf '%s' "$out$s"
}

pg_split() {
  local re='^(postgres(ql)?://)([^:@/]*):([^@]*)@(.*)$'
  if [[ $1 =~ $re ]]; then
    PG_URL="${BASH_REMATCH[1]}${BASH_REMATCH[3]}@${BASH_REMATCH[5]}"
    PG_PASS=$(pct_decode "${BASH_REMATCH[4]}")
  else
    PG_URL=$1
    PG_PASS=
  fi
}

with_db() {
  local url=$1
  shift
  pg_split "$url"
  PGPASSWORD=$PG_PASS PGCONNECT_TIMEOUT=10 "$@" -w -d "$PG_URL"
}
