#!/usr/bin/env bash
# Contract tests for the optional-container isolation state (three-state
# boundary, task feat/node-balance-hc-isolation, Workstream 3).
#
# The container state's boundary is the outer container plus the mount plan
# deploy/docker/run-inherit.sh builds. These tests pin, without a docker
# daemon (the launcher supports --dry-run):
#   - the image builds the real `spawn-hc` workspace crate (the stale
#     `spawn-herdr-core` package name made the image build fail);
#   - the launcher mounts only the dedicated data/workspace dirs writable,
#     the config and host toolchains read-only, and never the live
#     spawn-rsi/spawn-node state, the immutable CAS store, ~/.ssh or the
#     node key;
#   - the image runs non-root and selects the container view.
set -euo pipefail

here=$(cd "$(dirname "$0")/.." && pwd)
dockerfile=$here/deploy/docker/Dockerfile
runner=$here/deploy/docker/run-inherit.sh

failures=0
passed=0
check() { # check <description> <command...>
  local what=$1
  shift
  if "$@" >/dev/null 2>&1; then
    printf 'ok   %s\n' "$what"
    passed=$((passed + 1))
  else
    printf 'FAIL %s\n' "$what"
    failures=$((failures + 1))
  fi
}

check "Dockerfile is a regular file" [ -f "$dockerfile" ]
check "Dockerfile builds the spawn-hc workspace crate" \
  bash -c 'grep -qE "^[[:space:]]*-p spawn-hc --bin spawn-hc[[:space:]]*$" "$1"' _ "$dockerfile"
check "Dockerfile build no longer selects the stale spawn-herdr-core package" \
  bash -c '! grep -qE "(^|[[:space:]])-p[[:space:]]+spawn-herdr-core([[:space:]]|$)" "$1"' _ "$dockerfile"
check "Dockerfile copies the spawn-hc release binary" \
  grep -q "COPY --from=builder /src/target/release/spawn-hc /usr/local/bin/spawn-hc" "$dockerfile"
check "Dockerfile runs as the non-root spawn user" grep -qE '^USER spawn$' "$dockerfile"
check "Dockerfile selects SPAWN_ENGINE_VIEW=container" \
  grep -q 'SPAWN_ENGINE_VIEW=container' "$dockerfile"
check "run-inherit.sh passes bash syntax" bash -n "$runner"

scratch=$(mktemp -d "${TMPDIR:-/tmp}/test-docker-boundary.XXXXXX")
trap 'chmod -R u+w "$scratch" 2>/dev/null || true; rm -rf "$scratch"' EXIT

data=$scratch/data
repo=$scratch/repo
cfg=$scratch/spawn.toml
home=$scratch/home
mkdir -p "$data" "$repo" "$home"
printf '[spawn]\n' >"$cfg"

# Empty HOME: no host toolchain/gitconfig mounts are auto-added, so the
# plan is the deterministic minimal contract. `env -i` also drops proxy
# variables that could add unrelated -e tokens.
plan=$(env -i PATH="$PATH" HOME="$home" TMPDIR="${TMPDIR:-/tmp}" \
  bash "$runner" --data-dir "$data" --repo "$repo" --config "$cfg" --dry-run)
printf '%s\n' "$plan" >"$scratch/plan.txt"

check "dry-run plans a docker run" \
  bash -c 'grep -q "docker run --rm -i" "$1"' _ "$scratch/plan.txt"
check "dedicated data dir is mounted rw at /var/lib/spawn" \
  bash -c 'grep -Fq "$1:/var/lib/spawn:rw" "$2"' _ "$data" "$scratch/plan.txt"
check "isolated workspace repo is mounted rw at /repo" \
  bash -c 'grep -Fq "$1:/repo:rw" "$2"' _ "$repo" "$scratch/plan.txt"
check "config file is mounted read-only" \
  bash -c 'grep -Fq "$1:/etc/spawn/spawn.toml:ro" "$2"' _ "$cfg" "$scratch/plan.txt"
check "plan sets SPAWN_ENGINE_VIEW=container" \
  bash -c 'grep -q "SPAWN_ENGINE_VIEW=container" "$1"' _ "$scratch/plan.txt"
check "plan never mounts live spawn state, CAS, ssh or the node key" \
  bash -c '! grep -E "spawn-rsi|\.spawn-node|/cas([/:]|$)|\.ssh|node\.key" "$1"' _ "$scratch/plan.txt"

# Minimal invocation without --repo/--config: only the data mount.
minimal=$(env -i PATH="$PATH" HOME="$home" TMPDIR="${TMPDIR:-/tmp}" \
  bash "$runner" --data-dir "$data" --dry-run)
check "minimal plan mounts the data dir rw and adds no repo/config mount" \
  bash -c 'echo "$2" | grep -Fq "$1:/var/lib/spawn:rw" && ! echo "$2" | grep -q "/repo" && ! echo "$2" | grep -q "spawn.toml"' \
  _ "$data" "$minimal"

# The host toolchain inheritance, when a populated HOME is given, is always
# read-only (the script's loop appends `:ro` for every toolchain path).
toolhome=$scratch/toolhome
mkdir -p "$toolhome/.rustup" "$toolhome/.local/bin"
toolplan=$(env -i PATH="$PATH" HOME="$toolhome" TMPDIR="${TMPDIR:-/tmp}" \
  bash "$runner" --data-dir "$data" --dry-run)
check "inherited host toolchains are mounted read-only" \
  bash -c 'echo "$2" | grep -Fq "$1/.rustup:/home/spawn/.rustup:ro"' \
  _ "$toolhome" "$toolplan"
check "toolchain inheritance never mounts a writable host home" \
  bash -c '! echo "$1" | grep -E "\.rustup:[^ ]*:rw|\.local/bin:[^ ]*:rw"' _ "$toolplan"

echo "docker-boundary: $passed passed, $failures failed"
[ "$failures" = 0 ]
