#!/usr/bin/env bash
# Incremental fast-gate runner (CORE.md #3): run only the checks affected by changed paths.
# shellcheck disable=SC2221,SC2222
set -euo pipefail

BASE="" DRY_RUN=0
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

if [ -n "$BASE" ]; then
  hygiene_bad=0
  while IFS= read -r c; do
    [ -n "$c" ] || continue
    an=$(git log -1 --format='%an' "$c") cn=$(git log -1 --format='%cn' "$c")
    if printf '%s\n%s\n' "$an" "$cn" | grep -Fqi 'ByteDance User'; then
      echo "check-changed: $c forbids identity name '$an'/'$cn' (ByteDance User)" >&2; hygiene_bad=1
    fi
    if git log -1 --format='%B' "$c" | grep -Eqi '^co-authored-by:'; then
      echo "check-changed: $c forbids a Co-Authored-By trailer" >&2; hygiene_bad=1
    fi
  done < <(git rev-list "$BASE..HEAD")
  [ "$hygiene_bad" -eq 0 ] || { echo "check-changed: commit hygiene failed for $BASE..HEAD" >&2; exit 1; }
fi

collect_files() {
  local args=(-z --name-only)
  [ -z "${1:-}" ] || args+=(--diff-filter="$1")
  [ -z "$BASE" ] || git diff "${args[@]}" "$BASE...HEAD"
  git diff "${args[@]}"; git diff --cached "${args[@]}"; git ls-files -z --others --exclude-standard
}

CHANGED=()
while IFS= read -r -d '' f; do
  [ -n "$f" ] && CHANGED+=("$f")
done < <(collect_files | LC_ALL=C sort -zu)
[ "${#CHANGED[@]}" -gt 0 ] || { echo "check-changed: no changed files" >&2; exit 0; }
AD_FILES=()
while IFS= read -r -d '' f; do
  [ -n "$f" ] && AD_FILES+=("$f")
done < <(collect_files ADR | LC_ALL=C sort -zu)
STAGED=0
git diff --cached --quiet || STAGED=1

NEED_HEALTH=0 NEED_WEB=0 NEED_FEATURES_MANIFEST=0 NEED_AD_FEATURES=0
NEED_STATIC_GUARDS=0 NEED_CLI_USAGE=0 NEED_DOCS=0 NEED_CAIRN_WIRING=0
CRATES=() SH_FILES=() RSI_SH_FILES=()
for f in "${CHANGED[@]}"; do
  case "$f" in crates/*|scripts/*|deploy/*|web/src/*|Cargo.toml|gate.toml) NEED_HEALTH=1 ;; esac
  case "$f" in *.rs|spec/cairn/*|crates/spawn-postgres/sql/schema.sql|scripts/check-cairn-wiring.py) NEED_CAIRN_WIRING=1 ;; esac
  case "$f" in web/*) NEED_WEB=1 ;; esac
  case "$f" in docs/feature-map/*|gate.toml) NEED_FEATURES_MANIFEST=1 ;; esac
  case "$f" in docs/*|AGENTS.md|README*.md|gate.toml|web/src/App.tsx|web/src/navigation.ts|crates/spawn-cli/src/serve.rs|crates/spawn-node-proto/src/terminal_bridge.rs|scripts/check-docs.py|deploy/*.md|deploy/*/*.md|web/*.md|web/*.sha256|crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256) NEED_DOCS=1 ;; esac
  case "$f" in crates/*) NEED_STATIC_GUARDS=1 ;; esac
  case "$f" in crates/spawn-cli/src/main.rs|crates/spawn-cli/src/serve.rs|docs/api.md) NEED_CLI_USAGE=1 ;; esac
  case "$f" in
    scripts/rsi/*.sh) [ -f "$f" ] && RSI_SH_FILES+=("$f") ;;
    deploy/*.sh|scripts/*.sh|scripts/*/*.sh|scripts/*/*/*.sh|rsi/scenarios/*.sh) [ -f "$f" ] && SH_FILES+=("$f") ;;
    spec/intent/*.intent) for c in spawn-core spawn-cli; do case " ${CRATES[*]:-} " in *" $c "*) ;; *) CRATES+=("$c") ;; esac; done ;;
  esac
  if [[ "$f" == crates/*/* ]]; then
    crate=${f#crates/}; crate=${crate%%/*}
    if [ -f "crates/$crate/Cargo.toml" ]; then
      case " ${CRATES[*]:-} " in *" $crate "*) ;; *) CRATES+=("$crate") ;; esac
    fi
  fi
done
if [ "${#AD_FILES[@]}" -gt 0 ]; then
  for f in "${AD_FILES[@]}"; do
    case "$f" in crates/*|scripts/*|deploy/*|web/*|rsi/*|docs/*|AGENTS.md|README*.md|.github/*|Cargo.toml|Cargo.lock|gate.toml) NEED_AD_FEATURES=1 ;; esac
  done
fi

run_cmd() {
  if [ "$DRY_RUN" -eq 1 ]; then
    printf '%s' "$1"; shift
    local arg
    for arg in "$@"; do printf ' %s' "$arg"; done
    printf '\n'; return 0
  fi
  printf '+ %s\n' "$*" >&2
  "$@"
}

[ -z "$BASE" ] || run_cmd git diff --check "$BASE...HEAD"
run_cmd git diff --check
[ "$STAGED" -eq 0 ] || run_cmd git diff --cached --check

# Dispatch declarative static/web/guard stages via spawn-gate verify on Linux;
# fall back gracefully only on non-Linux hosts or minimal test trees without gate.toml.
GATE_BIN=""
if [ -f gate.toml ]; then
  if [ -n "${SPAWN_GATE_BIN:-}" ]; then
    if [ -L "$SPAWN_GATE_BIN" ] || [ ! -f "$SPAWN_GATE_BIN" ] || [ ! -x "$SPAWN_GATE_BIN" ]; then
      echo "check-changed: SPAWN_GATE_BIN must be a regular executable file: $SPAWN_GATE_BIN" >&2
      exit 2
    fi
    GATE_BIN=$SPAWN_GATE_BIN
  elif [ "$(uname -s)" = "Linux" ] && [ -f scripts/rsi/gate-fetch.sh ]; then
    GATE_BIN=$(sh scripts/rsi/gate-fetch.sh spawn-gate)
  fi
fi

CHANGED_NUL=""
trap '[ -z "$CHANGED_NUL" ] || rm -f -- "$CHANGED_NUL"' EXIT

if [ -n "$GATE_BIN" ]; then
  verify_args=(verify --manifest gate.toml --profile pr)
  if [ -n "$BASE" ]; then
    verify_args+=(--git-base "$BASE")
  else
    CHANGED_NUL=$(mktemp "${TMPDIR:-/tmp}/check-changed.XXXXXX")
    printf '%s\0' "${CHANGED[@]}" >"$CHANGED_NUL"
    verify_args+=(--changed-nul "$CHANGED_NUL")
  fi
  if [ "$DRY_RUN" -eq 1 ]; then
    "$GATE_BIN" "${verify_args[@]}" --dry-run
  else
    printf '+ %s %s\n' "$GATE_BIN" "${verify_args[*]}" >&2
    "$GATE_BIN" "${verify_args[@]}"
  fi
else
  if [ "$NEED_DOCS" -eq 1 ] || ! git diff --quiet HEAD 2>/dev/null || { [ -n "$BASE" ] && ! git diff --quiet "$BASE...HEAD" 2>/dev/null; }; then
    run_cmd python3 -I scripts/check-docs.py
  fi
  [ "$NEED_HEALTH" -eq 0 ] || run_cmd python3 -I scripts/check-code-health.py --enforce
  if [ "$NEED_WEB" -eq 1 ]; then
    run_cmd pnpm --dir web exec tsc --noEmit
    run_cmd node web/scripts/checkDeadExports.mjs --enforce
    run_cmd npm --prefix web test
  fi
  if [ "$NEED_STATIC_GUARDS" -eq 1 ]; then
    run_cmd cargo test -p spawn-core --locked --test dependency_guard
    run_cmd cargo test -p spawn-postgres --locked --test env_boundary_guard
  fi
  if [ "$NEED_CLI_USAGE" -eq 1 ]; then
    run_cmd cargo test -p spawn-cli --bin spawn --locked -- \
      tests::the_table_holds_every_command_of_the_usage_once_and_no_retired_word \
      tests::every_verb_of_a_command_after_the_contracts_line_is_on_its_lines \
      tests::every_line_after_the_contracts_line_is_its_commands_own_usage
  fi
fi

if [ "${#CRATES[@]}" -gt 0 ]; then
  for crate in "${CRATES[@]}"; do
    run_cmd cargo clippy -p "$crate" --all-targets --locked -- -D warnings
    if [ -f "crates/$crate/src/lib.rs" ]; then
      run_cmd cargo test -p "$crate" --lib --locked
    else
      run_cmd cargo test -p "$crate" --bins --no-run --locked
    fi
  done
fi
[ "$DRY_RUN" -eq 1 ] || export SHELLCHECK_OPTS="${SHELLCHECK_OPTS:+$SHELLCHECK_OPTS }-S error"
[ "${#SH_FILES[@]}" -eq 0 ] || run_cmd shellcheck "${SH_FILES[@]}"
[ "${#RSI_SH_FILES[@]}" -eq 0 ] || run_cmd shellcheck -S error "${RSI_SH_FILES[@]}"
[ "$NEED_CAIRN_WIRING" -eq 0 ] || run_cmd python3 -I scripts/check-cairn-wiring.py
if [ -n "$GATE_BIN" ]; then
  if [ "$NEED_AD_FEATURES" -eq 1 ] && [ "$NEED_FEATURES_MANIFEST" -eq 0 ]; then
    run_cmd cargo run --bin spawn --locked -- features check --purity enforce --deps enforce
  fi
elif [ "$NEED_FEATURES_MANIFEST" -eq 1 ] || [ "$NEED_AD_FEATURES" -eq 1 ]; then
  run_cmd cargo run --bin spawn --locked -- features check --purity enforce --deps enforce
fi
