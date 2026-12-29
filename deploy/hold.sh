#!/usr/bin/env bash
# Hold landings on the Spawn source for an owner gate: deploy/hold.sh [<candidate>]
set -euo pipefail

PROG=hold
live=${SPAWN_LIVE:-$HOME/.local/share/spawn-rsi}
missions=$live/missions/spawn.git
repo=$(git rev-parse --show-toplevel 2>/dev/null || (cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P))
# shellcheck source=deploy/backup/lib.sh
. "$repo/deploy/backup/lib.sh"

[ $# -le 1 ] || die "usage: deploy/hold.sh [<candidate>] (see the header)"
candidate=${1:-$(git -C "$repo" rev-parse --short=12 HEAD)}
[ -n "$candidate" ] || die "no candidate: name the commit the owner gate judges"
[ -x "$live/bin/spawn" ] || die "no live binary $live/bin/spawn"
[ -f "$live/spawn.env" ] || die "no $live/spawn.env"

check_env_file() {
  local file=$1 line number=0 name value why=""
  [ -f "$file" ] || die "no $file"
  while IFS= read -r line || [ -n "$line" ]; do
    number=$((number + 1)); why=""
    if [[ $line == *$'\r' ]]; then why="CRLF line ending (use LF)"
    elif [[ $line =~ ^[[:space:]]*$ ]]; then continue
    elif [[ $line =~ ^[[:space:]]*# ]]; then [[ $line == *\\ ]] && why="# comment ending in backslash" || continue
    elif [[ $line =~ ^[[:space:]]*export[[:space:]] ]]; then why="leading 'export ' not supported by systemd EnvironmentFile"
    elif [[ $line =~ ^[A-Za-z_][A-Za-z0-9_]*= ]]; then
      name=${line%%=*} value=${line#"$name="}
      if [[ -z $value ]]; then continue
      elif [[ $value == \'* ]]; then [[ $value =~ ^\'[^\']*\'$ ]] && continue || why="unclosed single quote"
      elif [[ $value == \"* ]]; then [[ $value =~ ^\"[^\"\$\`\\]*\"$ ]] && continue || why="double quote contains \$, \`, \" or \\"
      elif [[ $value == *[[:space:]\$\`\;\&\|\(\)\<\>\"\'\\~]* ]]; then why="unquoted special character/whitespace"
      else continue; fi
    else why="not NAME=value, # comment, or blank line"; fi
    die "$file:$number: $why"
  done <"$file"
}
check_env_file "$live/spawn.env"

set -a
# shellcheck disable=SC1091
. "$live/spawn.env"
set +a

held=$("$live/bin/spawn" mission hold --source "$missions" --reason "owner gate $candidate") ||
  die "the hold on $missions was refused (above); nothing was held"
printf '%s\n' "$held"
main=$(printf '%s' "$held" | jq -er '.main') || die "the hold printed no main"
hold=$(printf '%s' "$held" | jq -r '.hold')
expires=$(printf '%s' "$held" | jq -r '.expires_ms')
log "held landings on $missions at main $main (hold $hold, expires at $(date -d "@$((expires / 1000))" '+%F %T %Z' 2>/dev/null || echo "${expires} ms"))"
log "gate $candidate against that main, then deploy/deploy.sh <verdict> releases the hold:"
cat <<EOF
  git fetch -q "$missions" main
  SPAWN_GATE_VERDICT=\$PWD/verdict.json sh scripts/rsi/gate.sh \\
    "\$(git rev-parse --absolute-git-dir)" $main $candidate <the RSI mission's scenarios dir>
EOF
