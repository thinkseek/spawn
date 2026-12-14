#!/usr/bin/env bash
# Fail-closed PostgreSQL client major-version gate for backup verify/drill systemd units.
set -euo pipefail

PROG=pg-client-check
MIN_MAJOR=${SPAWN_BACKUP_PG_MIN_MAJOR:-17}

die() { printf '%s: error: %s\n' "$PROG" "$*" >&2; exit 2; }
log() { printf '%s: %s\n' "$PROG" "$*"; }

pg_major_from_version() {
  local major
  major=$(printf '%s\n' "$1" | grep -oE '[0-9]+(\.[0-9]+)*' | head -n 1 | cut -d. -f1)
  [[ $major =~ ^[0-9]+$ ]] || return 1
  printf '%s\n' "$major"
}

resolve_pg_bin_dir() {
  if [ -n "${SPAWN_BACKUP_PG_BIN:-}" ]; then
    printf '%s\n' "$SPAWN_BACKUP_PG_BIN"
    return 0
  fi
  local globs=${SPAWN_PG_VERSIONED_GLOBS:-/usr/lib/postgresql/*/bin:/usr/pgsql-*/bin} glob d m best="" best_major=0 p
  local -a glob_list=()
  IFS=: read -r -a glob_list <<<"$globs"
  for glob in "${glob_list[@]}"; do
    # shellcheck disable=SC2086
    for d in $glob; do
      [ -d "$d" ] || continue
      m=${d%/bin}
      m=${m##*/}
      m=${m#postgresql-}
      m=${m#pgsql-}
      [[ $m =~ ^[0-9]+$ ]] || continue
      if [ "$m" -gt "$best_major" ]; then
        best_major=$m
        best=$d
      fi
    done
  done
  if [ -n "$best" ]; then
    printf '%s\n' "$best"
    return 0
  fi
  p=$(command -v pg_dump 2>/dev/null) && [ -n "$p" ] || return 1
  dirname -- "$p"
}

main() {
  [[ $MIN_MAJOR =~ ^[0-9]+$ ]] || die "SPAWN_BACKUP_PG_MIN_MAJOR is not a non-negative integer: $MIN_MAJOR"
  local bin_dir tool ver major missing=""
  bin_dir=$(resolve_pg_bin_dir) ||
    die "no PostgreSQL client tools found (pg_dump/pg_restore/psql): \
install postgresql-client-$MIN_MAJOR (PGDG) or set SPAWN_BACKUP_PG_BIN to the PG$MIN_MAJOR client bin directory"
  for tool in pg_dump pg_restore psql; do
    if [ ! -x "$bin_dir/$tool" ]; then
      missing="$missing $tool"
      continue
    fi
    ver=$("$bin_dir/$tool" --version 2>/dev/null) || die "cannot execute $bin_dir/$tool --version"
    major=$(pg_major_from_version "$ver") || die "cannot parse the $tool version output: $ver"
    if [ "$major" -lt "$MIN_MAJOR" ]; then
      die "$tool reports PostgreSQL client major $major at $bin_dir, but the backup verify/drill units require major >= $MIN_MAJOR \
(PG17 client compatibility with the PG17 server/drill database; an older pg_dump/pg_restore fails or restores incompatibly). \
Install the PostgreSQL $MIN_MAJOR client (Debian/Ubuntu: add the PGDG repo and apt install postgresql-client-$MIN_MAJOR) or \
set SPAWN_BACKUP_PG_BIN=$bin_dir's PG$MIN_MAJOR bin directory in a host-local drop-in (deploy/systemd/host-local)"
    fi
    log "$tool major $major ok: $ver"
  done
  [ -z "$missing" ] || die "required PostgreSQL client tool(s) not executable in $bin_dir:$missing"
  log "PostgreSQL client major >= $MIN_MAJOR verified in $bin_dir"
}

main "$@"
