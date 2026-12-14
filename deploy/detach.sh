# shellcheck shell=bash
# Start a detached transient user service that outlives the calling unit (sourced by deploy/deploy.sh).

detach_start() {
  local dt_unit=$1 dt_log=$2 dt_assignments=$3
  shift 3
  case ${1-} in setsid | */setsid)
    echo "detach_start: refused: $1 in front of the command: in a unit it forks, its parent exits and the unit stops with the command" >&2
    return 2
    ;;
  esac
  command -v systemd-run >/dev/null 2>&1 || return 1
  systemctl --user show-environment >/dev/null 2>&1 </dev/null || return 1
  systemd-run --user --quiet --collect --unit "$dt_unit" \
    -p Type=exec -p EnvironmentFile="$dt_assignments" \
    -p StandardOutput=append:"$dt_log" -p StandardError=append:"$dt_log" \
    -p WorkingDirectory="$HOME" -- "$@" </dev/null >/dev/null 2>&1
}

detach_assignments() {
  local da_file=$1 da_assignment da_value
  shift
  (umask 077 && : >"$da_file") || return 1
  for da_assignment in "$@"; do
    da_value=${da_assignment#*=}
    case $da_value in *$'\n'*) continue ;; esac
    da_value=${da_value//\\/\\\\}
    printf '%s="%s"\n' "${da_assignment%%=*}" "${da_value//\"/\\\"}" >>"$da_file"
  done
}
