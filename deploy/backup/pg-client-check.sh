#!/usr/bin/env bash
# pg-client-check.sh — fail-closed PostgreSQL client major-version gate for
# the backup verify/drill systemd units (issue #348; the 2026-11-30 VM
# backup fixes: PG17 client, MemoryMax=2G, disk-backed scratch).
#
# The six spawn-backup-verify / spawn-backup-restore-drill*.service units run
# this as ExecStartPre before `spawn backup verify|restore-drill`. The Rust
# backup command shells out to pg_dump/pg_restore/psql (Settings.pg_tool:
# $SPAWN_BACKUP_PG_BIN/<tool> when set, else the bare name on PATH). A
# client older than the PG17 server/drill database fails mid-run with a
# cryptic pg_dump version error or restores incompatibly; this gate checks
# the client major up front and exits 2 (a "cannot run" status the units'
# RestartPreventExitStatus already excludes from retries) with an actionable
# message.
#
# Resolution order for the client bin directory:
#   1. SPAWN_BACKUP_PG_BIN (the same directory the Rust backup uses);
#   2. the newest versioned distro directory discovered under
#      SPAWN_PG_VERSIONED_GLOBS (default /usr/lib/postgresql/*/bin and
#      /usr/pgsql-*/bin, highest major wins — the PGDG/Debian and RHEL
#      layouts);
#   3. the directory of pg_dump found on PATH.
# The required minimum major is SPAWN_BACKUP_PG_MIN_MAJOR (default 17).
# No secret is read or printed; only tool versions and paths are logged.
set -euo pipefail

PROG=pg-client-check
MIN_MAJOR=${SPAWN_BACKUP_PG_MIN_MAJOR:-17}

die() { printf '%s: error: %s\n' "$PROG" "$*" >&2; exit 2; }
log() { printf '%s: %s\n' "$PROG" "$*"; }

# pg_major_from_version <version-output>: extract the major version from
# strings like "pg_dump (PostgreSQL) 17.5 (Debian 17.5-1.pgdg12+1)" or
# "psql (PostgreSQL) 16.4". The first dotted/numeric version token's first
# component is the major.
pg_major_from_version() {
  local out=$1 major
  major=$(printf '%s\n' "$out" | grep -oE '[0-9]+(\.[0-9]+)*' | head -n 1 | cut -d. -f1)
  [[ $major =~ ^[0-9]+$ ]] || return 1
  printf '%s\n' "$major"
}

# resolve_pg_bin_dir: echo the directory whose pg_dump/pg_restore/psql the
# backup run will use. Returns 1 when no client can be located.
resolve_pg_bin_dir() {
  if [ -n "${SPAWN_BACKUP_PG_BIN:-}" ]; then
    printf '%s\n' "$SPAWN_BACKUP_PG_BIN"
    return 0
  fi
  local globs=${SPAWN_PG_VERSIONED_GLOBS:-/usr/lib/postgresql/*/bin:/usr/pgsql-*/bin}
  local -a glob_list=()
  IFS=: read -r -a glob_list <<<"$globs"
  local glob d m best="" best_major=0
  for glob in "${glob_list[@]}"; do
    # shellcheck disable=SC2086 # glob must expand (or stay literal, then -d fails)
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
  local p
  p=$(command -v pg_dump 2>/dev/null) || return 1
  [ -n "$p" ] || return 1
  dirname -- "$p"
}

main() {
  [[ $MIN_MAJOR =~ ^[0-9]+$ ]] ||
    die "SPAWN_BACKUP_PG_MIN_MAJOR is not a non-negative integer: $MIN_MAJOR"
  local bin_dir
  bin_dir=$(resolve_pg_bin_dir) ||
    die "no PostgreSQL client tools found (pg_dump/pg_restore/psql): install postgresql-client-$MIN_MAJOR (PGDG) or set SPAWN_BACKUP_PG_BIN to the PG$MIN_MAJOR client bin directory"
  local tool ver major missing=""
  for tool in pg_dump pg_restore psql; do
    if [ ! -x "$bin_dir/$tool" ]; then
      missing="$missing $tool"
      continue
    fi
    ver=$("$bin_dir/$tool" --version 2>/dev/null) ||
      die "cannot execute $bin_dir/$tool --version"
    major=$(pg_major_from_version "$ver") ||
      die "cannot parse the $tool version output: $ver"
    if [ "$major" -lt "$MIN_MAJOR" ]; then
      die "$tool reports PostgreSQL client major $major at $bin_dir, but the backup verify/drill units require major >= $MIN_MAJOR (PG17 client compatibility with the PG17 server/drill database; an older pg_dump/pg_restore fails or restores incompatibly). Install the PostgreSQL $MIN_MAJOR client (Debian/Ubuntu: add the PGDG repo and apt install postgresql-client-$MIN_MAJOR) or set SPAWN_BACKUP_PG_BIN=$bin_dir's PG$MIN_MAJOR bin directory in a host-local drop-in (deploy/systemd/host-local)"
    fi
    log "$tool major $major ok: $ver"
  done
  if [ -n "$missing" ]; then
    die "required PostgreSQL client tool(s) not executable in $bin_dir:$missing"
  fi
  log "PostgreSQL client major >= $MIN_MAJOR verified in $bin_dir"
}

main "$@"
