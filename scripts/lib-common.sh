# Shared bash 4.4+ CLI helpers for scripts/*.sh (sourced, non-executable).
# shellcheck shell=bash

require_bash44() {
  if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 4 ]; }; then
    echo "$1: bash >= 4.4 is required" >&2
    exit 1
  fi
}

say() { printf '%s: %s\n' "${prog:-${0##*/}}" "$*"; }
warn() { printf '%s: %s\n' "${prog:-${0##*/}}" "$*" >&2; }
die() { warn "${die_prefix:-refused: }$*"; exit 1; }
die_usage() { warn "$*"; exit 2; }
usage() { sed -n '2,/^set -euo/p' "${usage_src:-$0}" | sed '$d; s/^# \{0,1\}//' >&2; exit 2; }
now_ms() { python3 -I -c 'import time; print(int(time.monotonic() * 1000))'; }
rm_tree() {
  python3 -I -c 'import shutil, sys; [shutil.rmtree(p, ignore_errors=True) for p in sys.argv[1:] if p]' "$@"
}
redact_url() {
  printf '%s' "$1" | sed -E \
    -e 's#(://)[^/?#[:space:]]*@#\1<redacted>@#g' \
    -e 's#([A-Za-z][A-Za-z0-9+.-]*://[^[:space:]?#]+)[?#][^[:space:]]*#\1#g'
}
# shellcheck disable=SC2329
init_sha256_tools() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256_of() { sha256sum -- "$1" | cut -d' ' -f1; }
    sha256_check_strict() {
      if sha256sum --help 2>&1 | grep -q -- '--strict'; then sha256sum -c --strict -- "$1"
      else sha256sum -c -- "$1"
      fi
    }
  elif command -v shasum >/dev/null 2>&1; then
    sha256_of() { shasum -a 256 -- "$1" | cut -d' ' -f1; }
    sha256_check_strict() { shasum -a 256 -c -- "$1"; }
  else
    die "neither sha256sum nor shasum is installed"
  fi
}
tar_repro_gz() { # <src-dir> <out-tar-gz>
  local -a opts=()
  ! tar --version 2>/dev/null | grep -q 'GNU tar' || opts=(--sort=name --owner=0 --group=0 --numeric-owner --mtime=@0)
  tar -c "${opts[@]}" -C "$1" -f - . | gzip -n -9 > "$2"
}
