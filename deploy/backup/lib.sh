# shellcheck shell=bash
# Shared helpers for pg-backup.sh, pg-restore-drill.sh, and deploy/hold.sh.

SPAWN_ENV_FILE=${SPAWN_ENV_FILE:-$HOME/.local/share/spawn-rsi/spawn.env}
SPAWN_R2_ENV_FILE=${SPAWN_R2_ENV_FILE:-$HOME/.config/spawn/r2.env}
SPAWN_BACKUP_KEY_DIR=${SPAWN_BACKUP_KEY_DIR:-$HOME/.config/spawn}
if [ -z "${SPAWN_BACKUP_KEY_FILE-}" ]; then
  if [ -n "${CREDENTIALS_DIRECTORY-}" ] && { [ -e "$CREDENTIALS_DIRECTORY/backup.key.k1" ] || [ -L "$CREDENTIALS_DIRECTORY/backup.key.k1" ]; }; then
    SPAWN_BACKUP_KEY_FILE=$CREDENTIALS_DIRECTORY/backup.key.k1
  elif [ -n "${CREDENTIALS_DIRECTORY-}" ] && { [ -e "$CREDENTIALS_DIRECTORY/backup.encryption-key" ] || [ -L "$CREDENTIALS_DIRECTORY/backup.encryption-key" ]; }; then
    SPAWN_BACKUP_KEY_FILE=$CREDENTIALS_DIRECTORY/backup.encryption-key
  else
    SPAWN_BACKUP_KEY_FILE=$SPAWN_BACKUP_KEY_DIR/backup.key.k1
    [ -e "$SPAWN_BACKUP_KEY_FILE" ] || SPAWN_BACKUP_KEY_FILE=$SPAWN_BACKUP_KEY_DIR/backup.key
  fi
fi
SPAWN_BACKUP_DIR=${SPAWN_BACKUP_DIR:-$HOME/.local/share/spawn-rsi/backups}
SPAWN_LIVE_PG_CONTAINER=${SPAWN_LIVE_PG_CONTAINER:-spawn-rsi-pg}
R2_KEY_RE='^postgres/(daily|weekly|monthly)/spawn-[0-9]{8}-[0-9]{6}\.dump\.gpg$'

die() { echo "$PROG: error: $*" >&2; exit 1; }
log() { echo "$PROG: $*"; }
warn() { echo "$PROG: warning: $*" >&2; }

rm_tree() {
  [ -e "$1" ] || [ -L "$1" ] || return 0
  python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$1"
}

need_tools() {
  local t
  for t in "$@"; do command -v "$t" >/dev/null 2>&1 || die "required tool not found: $t"; done
}

key_files() {
  local dir found all=
  for dir in "$SPAWN_BACKUP_KEY_DIR" "$(dirname "$SPAWN_BACKUP_KEY_FILE")"; do
    [ -d "$dir" ] || continue
    found=$(find "$dir" -maxdepth 1 -name 'backup.key*') || return 1
    [ -z "$found" ] || all+=$found$'\n'
  done
  [ -z "$all" ] || printf '%s' "$all" | LC_ALL=C sort -u
}

other_key() {
  local file held
  held=$(key_files) || return 1
  while IFS= read -r file; do
    [ -n "$file" ] || continue
    case ${file##*/} in backup.key | backup.key.k1) continue ;; esac
    [ "$file" -ef "$SPAWN_BACKUP_KEY_FILE" ] && continue
    printf '%s\n' "$file"
    return 0
  done <<<"$held"
  return 0
}

check_private() {
  local mode
  [ -f "$1" ] || die "missing $1"
  mode=$(stat -c %a "$1") || die "cannot stat $1"
  case $mode in [4-7]00) ;; *) die "$1 has mode $mode; it holds a secret, chmod 600 it" ;; esac
}

keep_cred_path() {
  local p
  [ -n "${CREDENTIALS_DIRECTORY-}" ] || return 1
  p="$CREDENTIALS_DIRECTORY/$1"
  [ -e "$p" ] || [ -L "$p" ] || return 1
  printf '%s' "$p"
}

check_private_credential() {
  [ ! -L "$1" ] || die "credential $1 must not be a symlink"
  [ -s "$1" ] || die "credential $1 is empty"
  check_private "$1"
}

env_value() {
  local line
  line=$(grep -m1 "^$2=" "$1") || return 1
  line=${line#*=}
  case $line in
    \"*\") line=${line#\"}; line=${line%\"} ;;
    \'*\') line=${line#\'}; line=${line%\'} ;;
  esac
  printf '%s' "$line"
}

load_r2() {
  local r2_file
  if r2_file=$(keep_cred_path r2.credentials); then
    check_private_credential "$r2_file"
    R2_ENDPOINT=$(env_value "$r2_file" SPAWN_R2_ENDPOINT) || R2_ENDPOINT=${SPAWN_R2_ENDPOINT-}
    R2_BUCKET=$(env_value "$r2_file" SPAWN_R2_BUCKET) || R2_BUCKET=${SPAWN_R2_BUCKET-}
    [ -n "$R2_ENDPOINT" ] || die "SPAWN_R2_ENDPOINT not in $r2_file"
    [ -n "$R2_BUCKET" ] || die "SPAWN_R2_BUCKET not in $r2_file"
    R2_ACCESS_KEY_ID=$(env_value "$r2_file" SPAWN_R2_ACCESS_KEY_ID) || die "SPAWN_R2_ACCESS_KEY_ID not in $r2_file"
    R2_SECRET_ACCESS_KEY=$(env_value "$r2_file" SPAWN_R2_SECRET_ACCESS_KEY) || die "SPAWN_R2_SECRET_ACCESS_KEY not in $r2_file"
    [ -n "$R2_ACCESS_KEY_ID" ] || die "SPAWN_R2_ACCESS_KEY_ID is empty in $r2_file"
    [ -n "$R2_SECRET_ACCESS_KEY" ] || die "SPAWN_R2_SECRET_ACCESS_KEY is empty in $r2_file"
    R2_ENDPOINT=${R2_ENDPOINT%/}
    return 0
  fi
  check_private "$SPAWN_R2_ENV_FILE"
  R2_ENDPOINT=$(env_value "$SPAWN_R2_ENV_FILE" SPAWN_R2_ENDPOINT) || die "SPAWN_R2_ENDPOINT not in $SPAWN_R2_ENV_FILE"
  R2_BUCKET=$(env_value "$SPAWN_R2_ENV_FILE" SPAWN_R2_BUCKET) || die "SPAWN_R2_BUCKET not in $SPAWN_R2_ENV_FILE"
  R2_ACCESS_KEY_ID=$(env_value "$SPAWN_R2_ENV_FILE" SPAWN_R2_ACCESS_KEY_ID) || die "SPAWN_R2_ACCESS_KEY_ID not in $SPAWN_R2_ENV_FILE"
  R2_SECRET_ACCESS_KEY=$(env_value "$SPAWN_R2_ENV_FILE" SPAWN_R2_SECRET_ACCESS_KEY) || die "SPAWN_R2_SECRET_ACCESS_KEY not in $SPAWN_R2_ENV_FILE"
  R2_ENDPOINT=${R2_ENDPOINT%/}
}

load_live_url() {
  local cred_file extra="" eof=0
  if cred_file=$(keep_cred_path spawn.database-url); then
    check_private_credential "$cred_file"
    {
      IFS= read -r LIVE_URL || eof=1
      if [ "$eof" -eq 0 ] && IFS= read -r extra; then
        die "credential spawn.database-url must be a single line"
      fi
    } <"$cred_file"
    LIVE_URL=${LIVE_URL%$'\r'}
    [ -n "$LIVE_URL" ] || die "credential spawn.database-url is empty"
    return 0
  fi
  check_private "$SPAWN_ENV_FILE"
  LIVE_URL=$(env_value "$SPAWN_ENV_FILE" SPAWN_DATABASE_URL) || die "SPAWN_DATABASE_URL not in $SPAWN_ENV_FILE"
  [ -n "$LIVE_URL" ] || die "SPAWN_DATABASE_URL is empty in $SPAWN_ENV_FILE"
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

live_sql() {
  with_db "$LIVE_URL" env PGOPTIONS='-c default_transaction_read_only=on' psql -XAtq -v ON_ERROR_STOP=1 "$@"
}

pg_image() {
  if [ -n "${SPAWN_PG_IMAGE-}" ]; then
    printf '%s' "$SPAWN_PG_IMAGE"
  else
    docker inspect -f '{{.Config.Image}}' "$SPAWN_LIVE_PG_CONTAINER" 2>/dev/null ||
      die "cannot read the image of container $SPAWN_LIVE_PG_CONTAINER (set SPAWN_PG_IMAGE)"
  fi
}

s3() {
  curl --silent --show-error --fail-with-body --retry 3 --connect-timeout 20 --max-time 900 \
    --aws-sigv4 "aws:amz:auto:s3" \
    -H "x-amz-content-sha256: UNSIGNED-PAYLOAD" \
    -K <(printf 'user = "%s:%s"\n' "$R2_ACCESS_KEY_ID" "$R2_SECRET_ACCESS_KEY") \
    "$@"
}

object_url() { printf '%s/%s/%s' "$R2_ENDPOINT" "$R2_BUCKET" "$1"; }

list_objects() {
  local xml prefix=${1//\//%2F}
  xml=$(s3 "$R2_ENDPOINT/$R2_BUCKET?list-type=2&max-keys=1000&prefix=$prefix") ||
    die "listing s3://$R2_BUCKET/$1 failed: $xml"
  case $xml in *"<ListBucketResult"*) ;; *) die "unexpected ListObjectsV2 response" ;; esac
  [[ $xml != *"<IsTruncated>true</IsTruncated>"* ]] || warn "more than 1000 objects under $1; listing is partial"
  printf '%s' "$xml" | sed 's#<Contents>#\n<Contents>#g' | grep '^<Contents>' |
    sed -E 's#.*<Key>([^<]*)</Key>.*<Size>([0-9]+)</Size>.*#\1 \2#' | sort
}

gpg_common=(--batch --quiet --no-tty --pinentry-mode loopback --no-symkey-cache)
