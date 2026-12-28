#!/usr/bin/env bash
# Sync installed systemd user units against deploy/systemd (--check|--apply [<units-dir>]).
set -euo pipefail

say() { printf 'units: %s\n' "$*"; }
die2() { echo "units: $*" >&2; exit 2; }

mode=${1-}
case $mode in
  --check | --apply) ;;
  *) echo "usage: deploy/sync-units.sh --check|--apply [<units-dir>]" >&2; exit 2 ;;
esac
edge_mode=${SPAWN_DEPLOY_EDGE_MODE:-legacy}
case $edge_mode in
  legacy | go-uds) ;;
  *) die2 "invalid SPAWN_DEPLOY_EDGE_MODE '$edge_mode' (expected legacy or go-uds)" ;;
esac
src=${2:-$(cd "$(dirname "$0")" && pwd)/systemd}
[ -d "$src" ] || die2 "no directory $src"
unit_dir=${SPAWN_UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}

is_phase2_unit() {
  case $1 in
    spawn-core.service | spawn-node-edge.service | spawn-node-gw.service | spawn-node-out.service) return 0 ;;
    *) return 1 ;;
  esac
}

install_unit_file() { # <src-file> <dest-file> <mode-ref-or-644>
  local src_f=$1 dest_f=$2 mode_arg=$3 tmp
  mkdir -p -- "$unit_dir" || die2 "could not create $unit_dir"
  tmp=$unit_dir/.${dest_f##*/}.sync.$$
  if [ "$mode_arg" = ref ]; then
    { cp "$src_f" "$tmp" && chmod --reference="$dest_f" "$tmp" && mv -f "$tmp" "$dest_f"; } ||
      { rm -f -- "$tmp"; die2 "could not install $dest_f from $src_f"; }
  else
    { cp "$src_f" "$tmp" && chmod "$mode_arg" "$tmp" && mv -f "$tmp" "$dest_f"; } ||
      { rm -f -- "$tmp"; die2 "could not install $dest_f from $src_f"; }
  fi
  say "installed ${dest_f##*/}"
}

check_phase2_units_dir() {
  local dir=$1 u conf
  for u in spawn-core.service spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
    [ -f "$dir/$u" ] && [ ! -L "$dir/$u" ] || die2 "go-uds mode requires regular unit file $dir/$u"
  done
  for u in spawn-node-edge.service spawn-node-gw.service spawn-node-out.service; do
    if grep -qiE 'spawn\.env|DATABASE_URL' "$dir/$u"; then
      die2 "go-uds mode refused: Go front unit $u references spawn.env or DATABASE_URL"
    fi
    shopt -s nullglob
    for conf in "$unit_dir/${u}.d"/*.conf; do
      [ -f "$conf" ] || continue
      if grep -qiE 'spawn\.env|DATABASE_URL' "$conf"; then
        shopt -u nullglob
        die2 "go-uds mode refused: drop-in $conf references spawn.env or DATABASE_URL"
      fi
    done
    shopt -u nullglob
  done
  grep -qE '^[[:space:]]*LoadCredential=typesafe\.api-key:/run/keep/typesafe\.api-key[[:space:]]*$' "$dir/spawn-node-out.service" ||
    die2 "go-uds mode refused: spawn-node-out.service missing LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key"
  grep -qE '^[[:space:]]*RestartPreventExitStatus=243[[:space:]]+78[[:space:]]*$' "$dir/spawn-node-out.service" ||
    die2 "go-uds mode refused: spawn-node-out.service missing RestartPreventExitStatus=243 78"
}

[ "$edge_mode" != go-uds ] || check_phase2_units_dir "$src"

listed() {
  [ -f "$src/host-local" ] &&
    sed -e 's/#.*//' "$src/host-local" | awk 'NF { print $1 }' | grep -qxF -- "$1"
}

same=0
active_relays=()
changed=() absent=() linked=() unlisted=() local_ok=()
shopt -s nullglob
for file in "$src"/spawn-*.service "$src"/spawn-*.timer "$src"/spawn-*.path; do
  name=${file##*/}
  dest=$unit_dir/$name
  if [ -L "$dest" ]; then
    linked+=("$name")
  elif [ ! -e "$dest" ]; then
    if [ "$edge_mode" = go-uds ] && is_phase2_unit "$name"; then
      changed+=("$name")
      if [ "$mode" = --apply ]; then install_unit_file "$file" "$dest" 644
      else say "missing (go-uds): $name (diff -u $dest $file)"
      fi
    else
      absent+=("$name")
    fi
  elif cmp -s "$file" "$dest"; then
    same=$((same + 1))
  else
    changed+=("$name")
    if [ "$mode" = --apply ]; then install_unit_file "$file" "$dest" ref
    else say "differs: $name (diff -u $dest $file)"
    fi
  fi
done
for dest in "$unit_dir"/spawn-*.service "$unit_dir"/spawn-*.timer "$unit_dir"/spawn-*.path; do
  name=${dest##*/}
  [ -e "$src/$name" ] && continue
  if listed "$name"; then local_ok+=("$name"); else unlisted+=("$name"); fi
done
for dest in "$unit_dir"/spawn-*.d/*.conf; do
  name=${dest#"$unit_dir"/}
  if listed "$name"; then local_ok+=("$name"); else unlisted+=("$name"); fi
done
shopt -u nullglob

# Issue #347: Keep -> relay rotation chains (path -> reload oneshot -> restart).
# The reload unit is absent on existing hosts and the generic absent rule only
# names it, so install it here when that host already runs the relay/path.
for relay in spawn-jev-relay spawn-model-relay; do
  [ -f "$src/$relay.path" ] || continue
  { [ -e "$unit_dir/$relay.service" ] || [ -e "$unit_dir/$relay.path" ]; } || continue
  active_relays+=("$relay")
  reload_name=$relay-reload.service
  if [ -f "$src/$reload_name" ] && [ ! -e "$unit_dir/$reload_name" ] && [ ! -L "$unit_dir/$reload_name" ]; then
    if [ "$mode" = --apply ]; then install_unit_file "$src/$reload_name" "$unit_dir/$reload_name" 644
    else say "missing (keep-relay chain): $reload_name (diff -u $unit_dir/$reload_name $src/$reload_name)"
    fi
    changed+=("$reload_name")
  fi
done

if [ "${#changed[@]}" -gt 0 ] && [ "$mode" = --apply ]; then
  systemctl --user daemon-reload
  say "daemon-reload"
  for name in "${changed[@]}"; do
    case $name in
      *.timer | *.path)
        systemctl --user try-restart "$name"
        say "try-restarted $name"
        ;;
      spawn-loop.service | spawn-integrate.service | spawn-serve.service) ;;
      spawn-core.service | spawn-node-edge.service | spawn-node-gw.service | spawn-node-out.service)
        [ "$edge_mode" = go-uds ] ||
          say "$name takes effect at its next start (now: systemctl --user try-restart $name)"
        ;;
      *) say "$name takes effect at its next start (now: systemctl --user try-restart $name)" ;;
    esac
  done
fi

if [ "$mode" = --apply ] && [ "${#active_relays[@]}" -gt 0 ]; then
  for relay in "${active_relays[@]}"; do
    systemctl --user enable --now "$relay.path"
    say "enabled and started $relay.path (Keep re-delivery restarts $relay.service via $relay-reload.service)"
  done
fi

verb=differ
[ "$mode" = --check ] || verb=installed
say "$unit_dir against $src: $same the same, ${#changed[@]} $verb"
[ "${#absent[@]}" -eq 0 ] || say "not installed here (the owner installs by hand, deploy/systemd/README.md): ${absent[*]}"
[ "${#linked[@]}" -eq 0 ] || say "symlinks, left alone: ${linked[*]}"
[ "${#local_ok[@]}" -eq 0 ] || say "host-local, listed: ${local_ok[*]}"
[ "${#unlisted[@]}" -eq 0 ] ||
  say "WARNING host-local and not listed in $src/host-local (move it into deploy/systemd, list it with its reason, or remove it): ${unlisted[*]}"
if [ "$mode" = --check ] && { [ "${#changed[@]}" -gt 0 ] || [ "${#unlisted[@]}" -gt 0 ]; }; then
  exit 1
fi
exit 0
