#!/usr/bin/env bash
# Incremental fast-gate runner (CORE.md #3): run only the checks affected by changed paths.
set -euo pipefail

BASE=""
DRY_RUN=0
while [ $# -gt 0 ]; do
  case "$1" in
    --base) [ $# -ge 2 ] || { echo "usage: $0 [--base <ref>] [--dry-run]" >&2; exit 2; }; BASE=$2; shift 2 ;;
    --base=*) BASE=${1#--base=}; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) echo "usage: $0 [--base <ref>] [--dry-run]"; exit 0 ;;
    *) echo "check-changed: unknown option '$1'" >&2; exit 2 ;;
  esac
done

cd "$(git rev-parse --show-toplevel)"

if [ -z "$BASE" ]; then
  if git rev-parse --verify --quiet origin/main >/dev/null 2>&1; then BASE="origin/main"
  elif git rev-parse --verify --quiet HEAD~1 >/dev/null 2>&1; then BASE="HEAD~1"
  fi
elif ! git rev-parse --verify --quiet "$BASE" >/dev/null 2>&1; then
  echo "check-changed: unknown base ref '$BASE'" >&2; exit 2
fi

collect_files() {
  local filter=${1:-}
  local args=(--name-only)
  if [ -n "$filter" ]; then args+=(--diff-filter="$filter"); fi
  if [ -n "$BASE" ]; then git diff "${args[@]}" "$BASE...HEAD"; fi
  git diff "${args[@]}"
  git diff --cached "${args[@]}"
  git ls-files --others --exclude-standard
}

mapfile -t CHANGED < <(collect_files | sed '/^$/d' | LC_ALL=C sort -u)
if [ "${#CHANGED[@]}" -eq 0 ]; then
  echo "check-changed: no changed files" >&2
  exit 0
fi
mapfile -t AD_FILES < <(collect_files ADR | sed '/^$/d' | LC_ALL=C sort -u)
STAGED=$(git diff --cached --name-only)

NEED_HEALTH=0
NEED_WEB=0
NEED_FEATURES=0
CRATES=()
SH_FILES=()

for f in "${CHANGED[@]}"; do
  case "$f" in crates/*|scripts/*|deploy/*|web/src/*|Cargo.toml) NEED_HEALTH=1 ;; esac
  case "$f" in web/*) NEED_WEB=1 ;; esac
  case "$f" in docs/feature-map/*) NEED_FEATURES=1 ;; esac
  case "$f" in scripts/*.sh|rsi/scenarios/*.sh) [ -f "$f" ] && SH_FILES+=("$f") ;; esac
  if [[ "$f" == crates/*/* ]]; then
    rest=${f#crates/}
    crate=${rest%%/*}
    if [ -f "crates/$crate/Cargo.toml" ]; then
      case " ${CRATES[*]:-} " in *" $crate "*) ;; *) CRATES+=("$crate") ;; esac
    fi
  fi
done

for f in "${AD_FILES[@]}"; do
  case "$f" in
    crates/*|scripts/*|deploy/*|web/*|rsi/*|docs/*|.github/*|Cargo.toml|Cargo.lock) NEED_FEATURES=1 ;;
  esac
done

run_cmd() {
  if [ "$DRY_RUN" -eq 1 ]; then
    printf '%s' "$1"; shift
    local arg
    for arg in "$@"; do printf ' %s' "$arg"; done
    printf '\n'
    return 0
  fi
  printf '+ %s\n' "$*" >&2
  "$@"
}

if [ -n "$BASE" ]; then run_cmd git diff --check "$BASE...HEAD"; fi
run_cmd git diff --check
if [ -n "$STAGED" ]; then run_cmd git diff --cached --check; fi
if [ "$NEED_HEALTH" -eq 1 ]; then run_cmd python3 -I scripts/check-code-health.py --enforce; fi
if [ "$NEED_WEB" -eq 1 ]; then
  run_cmd pnpm --dir web exec tsc --noEmit
  run_cmd node web/scripts/checkDeadExports.mjs --enforce
  run_cmd npm --prefix web test
fi
for crate in "${CRATES[@]}"; do
  run_cmd cargo clippy -p "$crate" --all-targets --locked -- -D warnings
  run_cmd cargo test -p "$crate" --lib --locked
done
if [ "${#SH_FILES[@]}" -gt 0 ]; then run_cmd shellcheck "${SH_FILES[@]}"; fi
if [ "$NEED_FEATURES" -eq 1 ]; then
  run_cmd cargo run --bin spawn --locked -- features check --purity enforce --deps enforce
fi
