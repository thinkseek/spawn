#!/bin/sh
# Domain matrix: Secret masking (`spawn mask`, `spawn mask-hook`, overlapping
# values, chunk boundaries), libpq passfile login, SQL control-record masking,
# and gate/engine secret protection contracts.
# Consolidates: 108, 109, 113, 117, 121, 170, 171, 206.
# Exit: 0 pass, 1 assertion fail, 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-secrets-masking
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] || controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-secrets-masking bb_mx_secrets psql jq od curl sed grep python3

# Case 1 (117, 121): spawn mask / mask-hook with overlapping secrets & chunked streams.
case_mask_cli_and_overlaps() {
    tok_a="bb-tok-alpha-9911" tok_b="bb-tok-alpha-9911-extended-2244" tok_c="alpha-9911-extended"
    umask 077
    printf 'KEY_A=%s\nKEY_B=%s\nKEY_C=%s\n' "$tok_a" "$tok_b" "$tok_c" >"$WORK/values.tsv"
    umask 022
    printf 'before %s middle %s tail %s end\n' "$tok_b" "$tok_a" "$tok_c" >"$WORK/input.txt"

    status=0
    "$SPAWN_BIN" mask --values "$WORK/values.tsv" <"$WORK/input.txt" >"$WORK/masked.txt" 2>"$WORK/mask.err" || status=$?
    [ "$status" -eq 0 ] || fail "[117/121] spawn mask exited $status: $(cat "$WORK/mask.err")"
    for needle in "$tok_a" "$tok_b" "$tok_c" "9911" "2244" "extended"; do
        grep -qF -- "$needle" "$WORK/masked.txt" && check_failed "[117/121] spawn mask left token fragment unmasked"
    done

    python3 -I - "$WORK/input.txt" <<'PY' | "$SPAWN_BIN" mask --values "$WORK/values.tsv" >"$WORK/streamed.txt" 2>"$WORK/stream.err"
import sys
data = open(sys.argv[1], "rb").read()
for i in range(0, len(data), 5):
    sys.stdout.buffer.write(data[i:i+5])
    sys.stdout.buffer.flush()
PY
    if grep -qF -- "9911" "$WORK/streamed.txt" || grep -qF -- "2244" "$WORK/streamed.txt"; then
        check_failed "[121] chunked stream left overlapping token unmasked"
    fi

    printf '{"tool_name":"Bash","tool_response":{"stdout":"found %s ok"}}\n' "$tok_b" >"$WORK/hook.json"
    status=0
    "$SPAWN_BIN" mask-hook --values "$WORK/values.tsv" <"$WORK/hook.json" >"$WORK/hook.out" 2>"$WORK/hook.err" || status=$?
    [ "$status" -eq 0 ] || fail "[117/121] spawn mask-hook exited $status: $(cat "$WORK/hook.err")"
    if grep -qF -- "2244" "$WORK/hook.out" || grep -qF -- "9911" "$WORK/hook.out"; then
        check_failed "[117/121] spawn mask-hook left secret in JSON response"
    fi

    mkdir -p "$WORK/valuesdir"
    bb_spawn_refuse "[121] spawn mask must refuse directory --values" mask --values "$WORK/valuesdir"
    bb_spawn_refuse "[121] spawn mask without --values must be refused" mask
    note "case 1 (117/121) passed"
}

# Case 2 (109): spawn resolves database password from PGPASSFILE (0600) when URL omits password.
case_pgpassfile_login() {
    pg_host=$(printf '%s' "$SPAWN_DATABASE_URL" | sed -E 's#^postgres(ql)?://([^:@]+):([^@]+)@([^:/]+):([0-9]+)/.*#\4#')
    pg_port=$(printf '%s' "$SPAWN_DATABASE_URL" | sed -E 's#^postgres(ql)?://([^:@]+):([^@]+)@([^:/]+):([0-9]+)/.*#\5#')
    pg_user=$(printf '%s' "$SPAWN_DATABASE_URL" | sed -E 's#^postgres(ql)?://([^:@]+):([^@]+)@([^:/]+):([0-9]+)/.*#\2#')
    pg_pass=$(printf '%s' "$SPAWN_DATABASE_URL" | sed -E 's#^postgres(ql)?://([^:@]+):([^@]+)@([^:/]+):([0-9]+)/.*#\3#')
    umask 077
    printf '%s:%s:*:%s:%s\n' "$pg_host" "$pg_port" "$pg_user" "$pg_pass" >"$WORK/pgpass"
    umask 022
    SPAWN_DATABASE_URL="postgres://$pg_user@$pg_host:$pg_port/$SPAWN_DB_NAME" PGPASSFILE=$WORK/pgpass \
        "$SPAWN_BIN" serve --address "127.0.0.1:0" --web "$WORK/web" >"$WORK/serve.log" 2>&1 &
    serve_pid=$!
    port=$(bb_wait_serve_port "$WORK/serve.log" 100) ||
        harness "[109] serve with PGPASSFILE did not start: $(head -c 300 "$WORK/serve.log")"
    base="http://127.0.0.1:$port"
    bb_api_get /api/fleet "$WORK/fleet.json"
    stop_serve
    expect_eq "$(jq -c '.health | type' "$WORK/fleet.json")" '"object"' \
        "[109] serve authenticated via PGPASSFILE and served /api/fleet"
    note "case 2 (109) passed"
}

# Case 3 (108, 113, 170, 171, 206): SQL control record free-text masking redacts credentials.
case_sql_control_masking() {
    bb_db_reset
    bb_spawn_ok "[171] mission add" mission add --text "Bb Mask: postgres://u:s3cr3tpass@db.example:5432/prod"
    bb_spawn_ok "[171] mission pause" mission pause --id 1 --reason "Bearer sk-ant-api03-fake998877665544332211"
    leaked=$(q "select count(*) from spawn_events where kind::text like '%s3cr3tpass%' or kind::text like '%fake998877665544332211%'")
    expect_eq "$leaked" "0" "[108/113/170/171/206] SQL control records mask URL passwords and API keys"
    note "case 3 (108/113/170/171/206) passed"
}

case_mask_cli_and_overlaps
case_pgpassfile_login
case_sql_control_masking
bb_expect_failures_empty
note "ok"
