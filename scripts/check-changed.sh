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

# Commit hygiene for the commits $BASE..HEAD introduces. Enforced in real and
# --dry-run modes; the range excludes BASE so legacy identity/trailer history
# is never scanned.
if [ -n "$BASE" ]; then
  hygiene_bad=0
  while IFS= read -r c; do
    [ -n "$c" ] || continue
    an=$(git log -1 --format='%an' "$c")
    cn=$(git log -1 --format='%cn' "$c")
    if printf '%s\n%s\n' "$an" "$cn" | grep -Fqi 'ByteDance User'; then
      echo "check-changed: $c forbids identity name '$an'/'$cn' (ByteDance User)" >&2
      hygiene_bad=1
    fi
    body=$(git log -1 --format='%B' "$c")
    if printf '%s' "$body" | grep -Eqi '^co-authored-by:'; then
      echo "check-changed: $c forbids a Co-Authored-By trailer" >&2
      hygiene_bad=1
    fi
  done < <(git rev-list "$BASE..HEAD")
  if [ "$hygiene_bad" -ne 0 ]; then
    echo "check-changed: commit hygiene failed for $BASE..HEAD" >&2
    exit 1
  fi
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
NEED_STATIC_GUARDS=0
NEED_CLI_USAGE=0
CRATES=()
SH_FILES=()

for f in "${CHANGED[@]}"; do
  case "$f" in crates/*|scripts/*|deploy/*|web/src/*|Cargo.toml) NEED_HEALTH=1 ;; esac
  case "$f" in web/*) NEED_WEB=1 ;; esac
  case "$f" in docs/feature-map/*) NEED_FEATURES=1 ;; esac
  case "$f" in crates/*) NEED_STATIC_GUARDS=1 ;; esac
  case "$f" in
    crates/spawn-cli/src/main.rs|crates/spawn-cli/src/serve.rs|docs/spawn-ipc-v1.md) NEED_CLI_USAGE=1 ;;
  esac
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
# Fast docs-link/registry/wild-file audit on any tracked change (working
# tree/index vs HEAD, or the committed $BASE...HEAD range).
if ! git diff --quiet HEAD 2>/dev/null || { [ -n "$BASE" ] && ! git diff --quiet "$BASE...HEAD" 2>/dev/null; }; then
  run_cmd python3 -I scripts/check-docs.py
fi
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
# Always-on zero-DB static contract guards for any crate change. These are
# source-tree audits, not database tests; they must never be gated on PG.
if [ "$NEED_STATIC_GUARDS" -eq 1 ]; then
  run_cmd cargo test -p spawn-core --locked --test dependency_guard
  run_cmd cargo test -p spawn-postgres --locked --test env_boundary_guard
fi
# The CLI usage table is a hard contract for the command surface and the IPC
# doc. Re-run its three table tests whenever the table source or contract doc
# moves (main.rs/serve.rs are the command/usage homes).
if [ "$NEED_CLI_USAGE" -eq 1 ]; then
  run_cmd cargo test -p spawn-cli --bin spawn --locked -- \
    tests::the_table_holds_every_command_of_the_usage_once_and_no_retired_word \
    tests::every_verb_of_a_command_after_the_contracts_line_is_on_its_lines \
    tests::every_line_after_the_contracts_line_is_its_commands_own_usage
fi
if [ "${#SH_FILES[@]}" -gt 0 ]; then run_cmd shellcheck "${SH_FILES[@]}"; fi
if [ "$NEED_FEATURES" -eq 1 ]; then
  run_cmd cargo run --bin spawn --locked -- features check --purity enforce --deps enforce
fi
