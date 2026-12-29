#!/usr/bin/env bash
# Contract tests for optional-container isolation (Dockerfile + run-inherit.sh --dry-run).
set -euo pipefail

here=$(cd "$(dirname "$0")/.." && pwd)
dockerfile=$here/deploy/docker/Dockerfile
runner=$here/deploy/docker/run-inherit.sh
# shellcheck source=deploy/test-common.sh
. "$here/deploy/test-common.sh"

run_plan() {
  local home_dir=$1; shift
  env -i PATH="$PATH" HOME="$home_dir" TMPDIR="${TMPDIR:-/tmp}" \
    bash "$runner" --data-dir "$data" "$@" --dry-run
}

no_match() { ! grep -qE "$1" "$2"; }

check "Dockerfile is a regular file" test -f "$dockerfile"
check "Dockerfile builds spawn-hc" grep -qE '^[[:space:]]*-p spawn-hc --bin spawn-hc[[:space:]]*$' "$dockerfile"
check "Dockerfile omits stale spawn-herdr-core" \
  no_match '(^|[[:space:]])-p[[:space:]]+spawn-herdr-core([[:space:]]|$)' "$dockerfile"
assert_grep "Dockerfile copies spawn-hc release binary" \
  "COPY --from=builder /src/target/release/spawn-hc /usr/local/bin/spawn-hc" "$dockerfile"
check "Dockerfile runs as non-root spawn user" grep -qE '^USER spawn$' "$dockerfile"
assert_grep "Dockerfile selects SPAWN_ENGINE_VIEW=container" "SPAWN_ENGINE_VIEW=container" "$dockerfile"
check "run-inherit.sh passes bash syntax" bash -n "$runner"
check "Dockerfile RUST_IMAGE version matches rust-toolchain.toml" bash -c '
  tc=$(sed -n "s/^channel = \"\([^\"]*\)\"/\1/p" "$1"); d=$(sed -n "s/^ARG RUST_IMAGE=rust:\([^-]*\)-bookworm$/\1/p" "$2")
  [ -n "$tc" ] && { [ "$tc" = "$d" ] || [ "$tc" = "$d.0" ]; }' _ "$here/rust-toolchain.toml" "$dockerfile"
check "Dockerfile clears apt lists portably" bash -c '
  grep -qF "find /var/lib/apt/lists -mindepth 1 -delete" "$1" && ! grep -qE "rm[[:space:]]+-rf /var/lib/apt/lists" "$1"' _ "$dockerfile"
dockerignore=$here/.dockerignore
check ".dockerignore is a regular file" test -f "$dockerignore"
for ig in '.git' 'target' '.claude' '**/.env*' '*.key' '*.pem' 'rsi' 'web/node_modules' \
  '**/*.key' '**/*.pem' '**/*.gpg' '**/*.env' '**/.env' '**/.env.*' '**/secrets/**' \
  '**/*.pk8' '**/*.pw' '**/*.url' 'scripts/rsi'; do
  check ".dockerignore excludes $ig" grep -qxF "$ig" "$dockerignore"
done

scratch=$(mktemp -d "${TMPDIR:-/tmp}/test-docker-boundary.XXXXXX")
trap 'chmod -R u+w "$scratch" 2>/dev/null || true; rm_tree "$scratch"' EXIT

data=$scratch/data repo=$scratch/repo cfg=$scratch/spawn.toml home=$scratch/home
mkdir -p "$data" "$repo" "$home"
printf '[spawn]\n' >"$cfg"

run_plan "$home" --repo "$repo" --config "$cfg" >"$scratch/plan.txt"
assert_grep "dry-run plans a docker run" "docker run --rm -i" "$scratch/plan.txt"
assert_grep "data dir mounted rw at /var/lib/spawn" "$data:/var/lib/spawn:rw" "$scratch/plan.txt"
assert_grep "workspace repo mounted rw at /repo" "$repo:/repo:rw" "$scratch/plan.txt"
assert_grep "config mounted read-only" "$cfg:/etc/spawn/spawn.toml:ro" "$scratch/plan.txt"
assert_grep "plan sets SPAWN_ENGINE_VIEW=container" "SPAWN_ENGINE_VIEW=container" "$scratch/plan.txt"
check "plan never mounts live spawn state, CAS, ssh or node key" \
  no_match 'spawn-rsi|\.spawn-node|/cas([/:]|$)|\.ssh|node\.key' "$scratch/plan.txt"

run_plan "$home" >"$scratch/minimal.txt"
assert_grep "minimal plan mounts data dir rw" "$data:/var/lib/spawn:rw" "$scratch/minimal.txt"
assert_not_grep "minimal plan omits /repo" "/repo" "$scratch/minimal.txt"
assert_not_grep "minimal plan omits spawn.toml" "spawn.toml" "$scratch/minimal.txt"

toolhome=$scratch/toolhome
mkdir -p "$toolhome/.rustup" "$toolhome/.local/bin"
run_plan "$toolhome" >"$scratch/toolplan.txt"
assert_grep "inherited host toolchains mounted read-only" \
  "$toolhome/.rustup:/home/spawn/.rustup:ro" "$scratch/toolplan.txt"
check "toolchain inheritance never mounts writable host home" \
  no_match '\.rustup:[^ ]*:rw|\.local/bin:[^ ]*:rw' "$scratch/toolplan.txt"

# Host ~/.cargo/config.toml is screened before mounting: tokens, credential
# providers and URL userinfo are refused; a plain config still mounts ro.
cargohome=$scratch/cargohome
mkdir -p "$cargohome/.cargo"
printf '[build]\njobs = 4\n' >"$cargohome/.cargo/config.toml"
run_plan "$cargohome" >"$scratch/cargoplan.txt"
assert_grep "safe host cargo config mounted read-only" \
  "$cargohome/.cargo/config.toml:/home/spawn/.cargo/config.toml:ro" "$scratch/cargoplan.txt"
for bad in \
  '[registries.crates-io]\ncredential-provider = "cargo:token"\n' \
  '[registry]\ntoken = "secret-value"\n' \
  '[source.private]\nregistry = "https://user:pass@example.com/index"\n'; do
  printf '%b' "$bad" >"$cargohome/.cargo/config.toml"
  run_plan "$cargohome" >"$scratch/cargoplan-bad.txt" 2>"$scratch/cargoplan-bad.err"
  check "unsafe host cargo config skipped" no_match 'cargo/config\.toml:.*:ro' "$scratch/cargoplan-bad.txt"
  assert_grep "unsafe host cargo config warns" "skipping host .cargo/config.toml" "$scratch/cargoplan-bad.err"
done

# Decoded TOML keys/values close unicode-escape and multiline-continuation bypasses.
cat >"$cargohome/.cargo/config.toml" <<'EOF'
[registry]
"tok\u0065n" = "secret-value"
EOF
run_plan "$cargohome" >"$scratch/cargoplan-bad.txt" 2>"$scratch/cargoplan-bad.err"
check "unicode-escaped token key skipped" no_match 'cargo/config\.toml:.*:ro' "$scratch/cargoplan-bad.txt"
assert_grep "unicode-escaped token key warns" "skipping host .cargo/config.toml" "$scratch/cargoplan-bad.err"

cat >"$cargohome/.cargo/config.toml" <<'EOF'
[source.private]
registry = "https://user:pass\
@example.com/index"
EOF
run_plan "$cargohome" >"$scratch/cargoplan-bad.txt" 2>"$scratch/cargoplan-bad.err"
check "continued TOML URL userinfo skipped" no_match 'cargo/config\.toml:.*:ro' "$scratch/cargoplan-bad.txt"
assert_grep "continued TOML URL userinfo warns" "skipping host .cargo/config.toml" "$scratch/cargoplan-bad.err"

cat >"$cargohome/.cargo/config.toml" <<'EOF'
[source.private]
registry = """https://user:pass@example.com/index"""
EOF
run_plan "$cargohome" >"$scratch/cargoplan-bad.txt" 2>"$scratch/cargoplan-bad.err"
check "multiline TOML URL userinfo skipped" no_match 'cargo/config\.toml:.*:ro' "$scratch/cargoplan-bad.txt"
assert_grep "multiline TOML URL userinfo warns" "skipping host .cargo/config.toml" "$scratch/cargoplan-bad.err"

cat >"$cargohome/.cargo/config.toml" <<'EOF'
[broken
EOF
run_plan "$cargohome" >"$scratch/cargoplan-bad.txt" 2>"$scratch/cargoplan-bad.err"
check "invalid TOML cargo config fails closed" no_match 'cargo/config\.toml:.*:ro' "$scratch/cargoplan-bad.txt"
assert_grep "invalid TOML cargo config warns" "skipping host .cargo/config.toml" "$scratch/cargoplan-bad.err"

# .gitconfig: safe config mounts ro; continuation-joined URL userinfo and
# quoted inline helpers are refused.
gitconfig=$cargohome/.gitconfig
cat >"$gitconfig" <<'EOF'
[user]
    name = Spawn User
    email = spawn@example.com
EOF
run_plan "$cargohome" >"$scratch/gitplan.txt"
assert_grep "safe host gitconfig mounted read-only" \
  "$gitconfig:/home/spawn/.gitconfig:ro" "$scratch/gitplan.txt"

cat >"$gitconfig" <<'EOF'
[url "https://user:pa\
ss@example.com/"]
    insteadOf = https://example.com/
EOF
run_plan "$cargohome" >"$scratch/gitplan-bad.txt" 2>"$scratch/gitplan-bad.err"
check "continued gitconfig URL userinfo skipped" no_match '\.gitconfig:.*:ro' "$scratch/gitplan-bad.txt"
assert_grep "continued gitconfig URL userinfo warns" "skipping host .gitconfig" "$scratch/gitplan-bad.err"

cat >"$gitconfig" <<'EOF'
[credential]
    helper = "!sh -c 'cat /run/secrets'"
EOF
run_plan "$cargohome" >"$scratch/gitplan-bad.txt" 2>"$scratch/gitplan-bad.err"
check "quoted inline gitconfig helper skipped" no_match '\.gitconfig:.*:ro' "$scratch/gitplan-bad.txt"
assert_grep "quoted inline gitconfig helper warns" "skipping host .gitconfig" "$scratch/gitplan-bad.err"

for bad_git in $'# harmless comment \\\n[url "https://user:pass@example.com/"]\n\tinsteadOf = x' \
  $'[credential]\n\thelper = ""!echo PWNED' $'url = https://user:pass"@"example.com/repo' \
  $'[url "https://"user:pass"@example.com/"]\n\tinsteadOf = x' $'[include]\n\tpath = /tmp/secret' \
  $'[includeIf "gitdir:~/work/"]\n\tpath = /tmp/secret' $'include.path = /tmp/secret' \
  $'[user]\n\tname = "bad\\qescape"'; do
  printf '%s\n' "$bad_git" >"$gitconfig"
  run_plan "$cargohome" >"$scratch/gitplan-bad.txt" 2>"$scratch/gitplan-bad.err"
  check "unsafe host gitconfig skipped" bash -c '! grep -qE "\.gitconfig:.*:ro" "$1" && grep -q "skipping host .gitconfig" "$2"' _ "$scratch/gitplan-bad.txt" "$scratch/gitplan-bad.err"
done

finish_suite "docker-boundary"
