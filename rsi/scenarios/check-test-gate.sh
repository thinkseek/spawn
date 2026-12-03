#!/bin/sh
set -eu
[ -f scripts/rsi/test-gate.sh ]||exit 0
base=${SPAWN_BASELINE_TREE-}
if [ -n "$base" ]&&[ -d "$base" ];then
same=1
for path in scripts/rsi scripts/disk.sh scripts/stage.sh scripts/pg-url.sh rsi/scenarios/protected \
rsi/scenarios/check-schema-upgrade.sh scripts/blackbox/scenario-db.sh \
crates/spawn-gate crates/spawn-check crates/spawn-sandbox;do
if [ -e "$path" ]||[ -e "$base/$path" ];then
diff -rq -- "$base/$path" "$path" >/dev/null 2>&1||{
same=""
echo "changed against the base: $path"
}
fi
done
if [ -n "$same" ];then
echo "the gate and its tests are the base's: not run"
exit 0
fi
fi
cargo test --offline --locked -p spawn-gate --test gate_contract
cargo build --offline --locked --quiet -p spawn-gate
gate_bin=${CARGO_TARGET_DIR:-$PWD/target}/debug/spawn-gate
if [ -L "$gate_bin" ]||[ ! -f "$gate_bin" ]||[ ! -x "$gate_bin" ];then
echo "check-test-gate: spawn-gate build output is not a regular non-symlink executable: $gate_bin" >&2
exit 3
fi
mkdir -p /tmp/test-gate "$HOME/test-gate"
exec bwrap --dev-bind / / --bind /tmp/test-gate "$HOME/test-gate" --chdir "$PWD" \
sh -c '
    set -eu
    root=$HOME/test-gate
    mkdir -p "$root/tree/rsi" "$root/tmp" "$root/bin"
    cp -a scripts "$root/tree/"
    cp -a rsi/scenarios "$root/tree/rsi/"
    cp -- "$1" "$root/bin/spawn-gate"
    chmod 0755 "$root/bin/spawn-gate"
    SPAWN_GATE_BIN="$root/bin/spawn-gate" TMPDIR="$root/tmp" exec sh "$root/tree/scripts/rsi/test-gate.sh"
    ' sh "$gate_bin"
