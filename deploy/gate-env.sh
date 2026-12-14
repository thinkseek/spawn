# shellcheck shell=bash
# Parse NUL-delimited SPAWN_GATE_ENV_FILE into caller's keep[], own, test_url, home.
gate_env_read() {
  local assignment name
  while IFS= read -r -d '' assignment; do
    name=${assignment%%=*}
    case $name in
    PATH | HOME | LANG | TMPDIR | CARGO_HOME | RUSTUP_HOME | SPAWN_GATE_MIN_FREE_GB | SPAWN_GATE_JOBS | SPAWN_GATE_HOST_JOBS | SPAWN_GATE_BUILD_JOBS)
      keep+=("$assignment") ;;
    SPAWN_GATE_PG_IMAGE | SPAWN_GATE_PG_BIN)
      own=${own:-${assignment#*=}}
      keep+=("$assignment")
      ;;
    SPAWN_TEST_DATABASE_URL) test_url=${assignment#*=} ;;
    esac
    [ "$name" != HOME ] || home=${assignment#*=}
  done <"$1"
}
