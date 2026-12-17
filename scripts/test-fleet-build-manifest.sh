#!/usr/bin/env bash
# Table-driven contract suite for scripts/fleet-build-manifest.sh + fleet-sync-node.sh.
# shellcheck disable=SC2012,SC2015,SC2016
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
build="$here/fleet-build-manifest.sh"
sync="$here/fleet-sync-node.sh"
root=$(mktemp -d "${TMPDIR:-/tmp}/test-fleet-build-manifest.XXXXXX")
trap 'python3 -I -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$root"' EXIT

pass=0; fail=0; out=""; rc=0
ok() { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -z "$out" ] || printf '%s\n' "$out" | sed 's/^/     | /'; }
assert() { local msg=$1; shift; if "$@"; then ok "$msg"; else bad "$msg"; fi; }

sum() { (command -v sha256sum >/dev/null && sha256sum "$1" || shasum -a 256 "$1") | cut -d' ' -f1; }
manifest_sum() { awk -v n="$2" '$2 == n { print $1 }' "$1"; }
make_bin() { printf '#!/bin/sh\n[ "${1-}" = --version ] && { echo "%s"; exit 0; }\nexit 0\n' "$2" >"$1"; chmod 0755 "$1"; }
run_build() { set +e; out=$(bash "$build" "$@" 2>&1); rc=$?; set -e; }
run_sync() { set +e; out=$(bash "$sync" --systemctl "$fake_systemctl" --health-interval 0 --health-timeout 5 "$@" 2>&1); rc=$?; set -e; }

spawn_sha=$(printf 'c%.0s' {1..40})
node_sha=$(printf 'd%.0s' {1..40})
fake_head=$(printf 'a%.0s' {1..40})
fake_systemctl="$root/systemctl"
printf '#!/bin/sh\necho "$*" >> "%s/systemctl.log"\n' "$root" >"$fake_systemctl"; chmod 0755 "$fake_systemctl"

bins="$root/target/release"; web="$root/web/dist"
mkdir -p "$bins" "$web/assets"
make_bin "$bins/spawn-node" v3-node; make_bin "$bins/spawn" v3-spawn; make_bin "$bins/spawn-hc" v3-hc
chmod 0644 "$bins/spawn-node"
echo '<html>v3</html>' >"$web/index.html"; echo 'console.log(3)' >"$web/assets/app.js"

# 1. Node mode + round-trip dry-run
out1="$root/out-node"; m="$out1/release.manifest"
run_build --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --out-dir "$out1"
assert "node build ok & clean layout" test "$rc" = 0 -a -f "$m" -a ! -e "$m.tmp" -a -x "$out1/spawn-node"
assert "node out dir exact files" test "$(ls -A "$out1" | sort | tr '\n' ' ')" = "release.manifest spawn-node "
assert "node manifest headers & checksum" bash -c '
  grep -qx "spawn_sha=$1" "$3" && grep -qx "node_sha=$2" "$3" \
  && grep -qx "artifacts=$(cd "$4" && pwd -P)" "$3" \
  && ! grep -Eq "  (spawn|spawn-hc|web\.tar\.gz)$" "$3" \
  && ! grep -Ev "^(#.*|spawn_sha=[0-9a-f]{40}|node_sha=[0-9a-f]{40}|artifacts=.+|[0-9a-f]{64}  [A-Za-z0-9._-]+)$" "$3"
' _ "$spawn_sha" "$node_sha" "$m" "$out1"
assert "node checksum matches staged & input" test "$(manifest_sum "$m" spawn-node)" = "$(sum "$out1/spawn-node")" -a "$(manifest_sum "$m" spawn-node)" = "$(sum "$bins/spawn-node")"

sync_bin="$root/sync-node/bin"; mkdir -p "$sync_bin"
run_sync --dry-run --manifest "$m" --bin-dir "$sync_bin"
assert "node dry-run sync accepts & changes nothing" bash -c '
  [ "$1" = 0 ] && grep -q "checksums: verified" <<<"$2" && grep -q "dry run: verified" <<<"$2" \
  && grep -q "spawn=$3 node=$4" <<<"$2" && [ -z "$(ls -A "$5")" ]
' _ "$rc" "$out" "$spawn_sha" "$node_sha" "$sync_bin"

# 2. Full mode + reproducible web.tar.gz + real sync + idempotency
out2="$root/out-full"; m2="$out2/release.manifest"
run_build --mode full --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --web-dir "$web" --out-dir "$out2"
assert "full build ok with 4 artifacts" test "$rc" = 0 -a "$(grep -Ec '^[0-9a-f]{64}  ' "$m2")" = 4
for f in spawn-node spawn spawn-hc web.tar.gz; do
  assert "full checksum $f" test "$(manifest_sum "$m2" "$f")" = "$(sum "$out2/$f")"
done
mkdir -p "$root/unpack"; tar -xzf "$out2/web.tar.gz" -C "$root/unpack"
assert "full web.tar.gz root layout" bash -c 'cmp -s "$1/index.html" "$2/index.html" && cmp -s "$1/assets/app.js" "$2/assets/app.js"' _ "$root/unpack" "$web"
if tar --version 2>/dev/null | grep -q 'GNU tar'; then
  first=$(sum "$out2/web.tar.gz"); sleep 1; touch "$web/index.html"
  run_build --mode full --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --web-dir "$web" --out-dir "$out2"
  assert "full web.tar.gz reproducible" test "$rc" = 0 -a "$(sum "$out2/web.tar.gz")" = "$first"
fi

sync_full="$root/sync-full/bin"; mkdir -p "$sync_full"
run_sync --dry-run --mode full --manifest "$m2" --bin-dir "$sync_full"
assert "full dry-run stages web" bash -c '[ "$1" = 0 ] && grep -q "staged web" <<<"$2"' _ "$rc" "$out"
: >"$root/systemctl.log"
run_sync --mode full --manifest "$m2" --bin-dir "$sync_full" --units "spawn-core.service"
assert "full real sync installs bins, web, state & restarts unit" bash -c '
  [ "$1" = 0 ] && cmp -s "$2/spawn-node" "$3/spawn-node" && cmp -s "$4/index.html" "$5/index.html" \
  && [ "$(cat "$2/.fleet-sync.state")" = "spawn_sha=$6 node_sha=$7 mode=full" ] \
  && grep -q "restart -- spawn-core.service" "$8"
' _ "$rc" "$sync_full" "$bins" "$root/sync-full/web" "$web" "$spawn_sha" "$node_sha" "$root/systemctl.log"
run_sync --mode full --manifest "$m2" --bin-dir "$sync_full"
assert "second sync already current" bash -c '[ "$1" = 0 ] && grep -q "already current" <<<"$2"' _ "$rc" "$out"

# 3. --artifacts-url, tamper refusal, rebuild
out3="$root/out-url"
run_build --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --out-dir "$out3" --artifacts-url "https://releases.example.invalid/spawn/$spawn_sha"
assert "artifacts-url written" bash -c '[ "$1" = 0 ] && grep -qx "artifacts=https://releases.example.invalid/spawn/$2" "$3/release.manifest"' _ "$rc" "$spawn_sha" "$out3"
mkdir -p "$root/sync-url/bin"
run_sync --dry-run --manifest "$out3/release.manifest" --artifacts "$out3" --bin-dir "$root/sync-url/bin"
assert "sync --artifacts override passes" test "$rc" = 0

echo tampered >>"$out1/spawn-node"
run_sync --dry-run --manifest "$m" --bin-dir "$sync_bin"
assert "tampered artifact refused" bash -c '[ "$1" = 1 ] && grep -q "sha256 mismatch for spawn-node" <<<"$2"' _ "$rc" "$out"

make_bin "$bins/spawn-node" v4-node
run_build --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --out-dir "$out1"
assert "rebuild updates checksum" test "$rc" = 0 -a "$(manifest_sum "$m" spawn-node)" = "$(sum "$bins/spawn-node")" -a "$(grep -c '  spawn-node$' "$m")" = 1
run_sync --dry-run --manifest "$m" --bin-dir "$sync_bin"
assert "rebuilt manifest round-trips" test "$rc" = 0

# 4. Data-driven refusal table
refused() {
  local label=$1 want=$2 dir="$root/refused-$pass-$fail"; shift 2
  run_build "$@" --out-dir "$dir"
  assert "refuse: $label (rc=$want)" test "$rc" = "$want" -a ! -e "$dir/release.manifest" -a ! -e "$dir/SHA256SUMS"
}
mkdir -p "$root/half" "$root/empty-web"; make_bin "$root/half/spawn-node" x
refused "short spawn sha" 1 --spawn-sha abc1234 --node-sha "$node_sha" --bin-dir "$bins"
refused "upper node sha" 1 --spawn-sha "$spawn_sha" --node-sha "${node_sha^^}" --bin-dir "$bins"
refused "missing bin dir" 1 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$root/nope"
refused "full missing spawn/hc" 1 --mode full --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$root/half" --web-dir "$web"
refused "full empty web dir" 1 --mode full --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --web-dir "$root/empty-web"
refused "full without --web-dir" 2 --mode full --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins"
refused "--web-dir in node mode" 2 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --web-dir "$web"
refused "unknown mode" 2 --mode half --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins"
refused "unknown arg" 2 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --what x
refused "missing --node-sha" 2 --spawn-sha "$spawn_sha" --bin-dir "$bins"
refused "URL userinfo" 1 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --artifacts-url "https://user:pw@releases.example.invalid/x"
assert "userinfo not echoed" bash -c '! grep -q "pw@" <<<"$1"' _ "$out"
refused "URL query string" 1 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --artifacts-url "https://releases.example.invalid/x?token=abc"
refused "non-http URL" 1 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --artifacts-url "file:///srv/x"
run_build --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --out-dir "$bins"
assert "refuse out-dir == bin-dir" test "$rc" = 1 -a ! -e "$bins/release.manifest"

# 5. Control-plane mode: live scan/landings/truth, external registry, prebuilt & bindings
cp_bins="$root/cp-bins"; cp_repo="$root/cp-repo"
mkdir -p "$cp_bins" "$cp_repo/docs/feature-map"
cat >"$cp_bins/spawn" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
h=$(printf 'a%.0s' {1..40}); b=$(printf 'b%.0s' {1..40})
cmd="${1-} ${2-}"; shift 2 || true
seen_root="" reg="" out_f="" args=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --root) seen_root=$2; args="$args --root $2"; shift 2 ;;
    --registry) reg=$2; args="$args --registry $2"; shift 2 ;;
    --out) out_f=$2; shift 2 ;;
    *) shift ;;
  esac
done
case "$cmd" in
  "features scan")
    rs=$(sha256sum -- "$reg" | cut -d' ' -f1)
    printf '{"root":"%s","registry_path":"%s","registry_writable":false,"read_only_reason":"precomputed","report":{"schema_version":1,"scanned_at_ms":1700000000000,"initiative_id":"spawn","boundary":{"project_name":"Spawn","description":"d","included_categories":[],"exclusions":[]},"counts":{"total_seen":2,"in_scope":2,"covered":2,"unassociated_wild":0,"stale_references":0,"explicit_exclusions":0,"multi_feature_files":0,"orphan_features":0,"invalid_relations":0},"unassociated_files":[],"stale_references":[],"excluded_files":[],"bidirectional_index":{"feature_to_files":{"cap-a":["crates/a/src/lib.rs"],"cap-b":["web/b.ts"]},"file_to_features":{"crates/a/src/lib.rs":["cap-a"],"web/b.ts":["cap-b"]}},"consistency":{"orphan_features":[],"dangling_relations":[],"self_links":[],"cycle_errors":[],"duplicate_feature_ids":[],"invalid_paths":[]}},"features":[{"id":"cap-a","title":"A","kind":"capability","parent":null,"summary":"","status_note":null,"file_count":1,"relations":[],"provenance":{}},{"id":"cap-b","title":"B","kind":"capability","parent":null,"summary":"","status_note":null,"file_count":1,"relations":[],"provenance":{}}],"snapshot_head":"%s","registry_sha256":"%s"}\n' "$seen_root" "$reg" "$h" "$rs" >"$out_f" ;;
  "features landings")
    case "${FAKE_LANDINGS-}" in
      shallow) echo "shallow clone" >&2; exit 1 ;;
      bad) printf '{"schema_version":1,"head":"%s","cards":{"cap-a":[{"sha":"%s","at_ms":1,"pr":0}]}}\n' "$h" "$b" >"$out_f" ;;
      *) rs=$(sha256sum -- "$reg" | cut -d' ' -f1)
         printf '{"schema_version":1,"head":"%s","registry_sha256":"%s","deliverables":{"cap-a":["crates/a/src/lib.rs"],"cap-b":["web/b.ts"]},"cards":{"cap-a":[{"sha":"%s","at_ms":1700000000000,"pr":304}],"cap-b":[]}}\n' "$h" "$rs" "$b" >"$out_f" ;;
    esac
    printf 'landings in %s:%s\n' "$PWD" "$args" >>"${FAKE_LOG:-/dev/null}" ;;
  "features truth")
    case "${FAKE_TRUTH-}" in
      fail) echo "no HEAD" >&2; exit 1 ;;
      bad) printf '{"schema_version":1,"project":"Fake","today":"2026-12-06","counts":{"by_code":{}},"findings":[],"purity":{"clean":true,"counts":{}},"graph":{"units":0,"files":0,"edges":0},"production_tree":{"excluded_test_edges":0},"snapshot_head":"not-a-commit","registry_sha256":"%s"}\n' "$(sha256sum -- "$reg" | cut -d' ' -f1)" >"$out_f" ;;
      *) rs=$(sha256sum -- "$reg" | cut -d' ' -f1)
         printf '{"schema_version":1,"project":"Spawn","root":".","registry_path":"docs/feature-map/registry.json","git_head":"%s","today":"2026-12-06","projection":{"internal":0,"external":0,"hierarchy":0,"structural":0},"counts":{"error":0,"warn":0,"info":0,"waived":0,"enforced_violations":0,"by_code":{}},"enforced_violations":[],"findings":[],"purity":{"schema_version":1,"clean":true,"counts":{"error":0,"warn":0,"by_code":{}},"findings":[]},"graph":{"units":2,"files":2,"edges":3,"diagnostics":0},"production_tree":{"edges":3,"excluded_test_edges":20001},"snapshot_head":"%s","registry_sha256":"%s"}\n' "$h" "$h" "$rs" >"$out_f"
         printf 'truth in %s --registry %s\n' "$PWD" "$reg" >>"${FAKE_LOG:-/dev/null}" ;;
    esac ;;
  *) [ "${cmd%% *}" = --version ] && echo "v3-spawn" || true ;;
esac
EOF
chmod 0755 "$cp_bins/spawn"; make_bin "$cp_bins/spawn-node-gateway" v3-gw; make_bin "$cp_bins/spawn-hc" v3-hc
cat >"$cp_repo/docs/feature-map/registry.json" <<'EOF'
{"schema_version":1,"initiative_id":"spawn","boundary":{"project_name":"Spawn","description":"d","included_categories":["tracked-source","docs"],"exclusions":[]},"features":[
{"id":"cap-a","title":"A","kind":"capability","parent":null,"summary":"","files":["crates/a/src/lib.rs"],"relations":[],"provenance":{}},
{"id":"cap-b","title":"B","kind":"capability","parent":null,"summary":"","files":["web/b.ts"],"relations":[],"provenance":{}}
]}
EOF

out_cp="$root/out-control-plane"; export FAKE_LOG="$root/fake-spawn.log"
run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo" --out-dir "$out_cp"
reg_sha=$(sum "$cp_repo/docs/feature-map/registry.json")
assert "control-plane build & exact artifact set" bash -c '
  [ "$1" = 0 ] && [ ! -e "$2/release.manifest" ] && (cd "$2" && sha256sum -c SHA256SUMS >/dev/null 2>&1) \
  && [ "$(ls -A "$2" | LC_ALL=C sort | tr "\n" " ")" = "SHA256SUMS feature-coverage.json feature-landings.json feature-truth.json registry.json spawn spawn-hc spawn-node-gateway web.tar.gz " ]
' _ "$rc" "$out_cp"
assert "control-plane JSONs 0644 & head/reg bound" bash -c '
  for j in feature-coverage.json feature-landings.json feature-truth.json registry.json; do [ -s "$1/$j" ] && [ ! -x "$1/$j" ] || exit 1; done
  jq -e --arg h "$2" --arg r "$3" ".snapshot_head == \$h and .registry_sha256 == \$r and .root == \".\" and .registry_path == \"docs/feature-map/registry.json\"" "$1/feature-coverage.json" >/dev/null
  jq -e --arg h "$2" --arg r "$3" ".head == \$h and .registry_sha256 == \$r and .deliverables == {\"cap-a\":[\"crates/a/src/lib.rs\"],\"cap-b\":[\"web/b.ts\"]}" "$1/feature-landings.json" >/dev/null
  jq -e --arg h "$2" --arg r "$3" ".snapshot_head == \$h and .registry_sha256 == \$r and .purity.clean == true and .production_tree.excluded_test_edges == 20001" "$1/feature-truth.json" >/dev/null
' _ "$out_cp" "$fake_head" "$reg_sha"

# Live failure paths + external registry
FAKE_LANDINGS=shallow refused "shallow landings" 1 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo"
assert "shallow landings message" grep -q "must be a full git clone" <<<"$out"
FAKE_LANDINGS=bad refused "bad landings shape" 1 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo"
FAKE_TRUTH=fail refused "truth failure" 1 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo"
FAKE_TRUTH=bad refused "bad truth shape" 1 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo"
refused "--feature-truth without coverage" 2 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-truth "$root/nope.json"

cp "$cp_repo/docs/feature-map/registry.json" "$root/ext-reg.json"
out_ext="$root/out-cp-ext"
run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo" --feature-registry "$root/ext-reg.json" --out-dir "$out_ext"
assert "external registry portable & zero host paths" bash -c '[ "$1" = 0 ] && ! grep -qF "$2" "$3/feature-coverage.json" && (cd "$3" && sha256sum -c SHA256SUMS >/dev/null 2>&1)' _ "$rc" "$root" "$out_ext"

# Prebuilt coverage + landings + truth
cp "$out_cp/feature-coverage.json" "$root/pre-cov.json"
cp "$out_cp/feature-landings.json" "$root/pre-land.json"
cp "$out_cp/feature-truth.json" "$root/pre-truth.json"
out_pre="$root/out-cp-pre"
run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-coverage "$root/pre-cov.json" --feature-landings "$root/pre-land.json" --feature-truth "$root/pre-truth.json" --feature-registry "$cp_repo/docs/feature-map/registry.json" --out-dir "$out_pre"
assert "prebuilt triple + truth passes" bash -c '[ "$1" = 0 ] && cmp -s "$2/feature-truth.json" "$3" && (cd "$2" && sha256sum -c SHA256SUMS >/dev/null 2>&1)' _ "$rc" "$out_pre" "$root/pre-truth.json"

refused "prebuilt without landings" 2 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-coverage "$root/pre-cov.json" --feature-registry "$cp_repo/docs/feature-map/registry.json"
refused "landings beside feature-root" 2 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo" --feature-landings "$root/pre-land.json"
refused "missing feature-root/coverage" 2 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web"
refused "coverage without registry" 2 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-coverage "$root/pre-cov.json"

# Table-driven prebuilt schema & binding negatives (coverage, landings, truth, registry)
neg_case() {
  local kind=$1 jq_expr=$2 needle=$3 dir="$root/neg-$pass-$fail"
  local cov="$root/pre-cov.json" land="$root/pre-land.json" reg="$cp_repo/docs/feature-map/registry.json" tr_args=()
  case "$kind" in
    cov) jq -c "$jq_expr" "$cov" >"$root/m.json"; cov="$root/m.json" ;;
    land) jq -c "$jq_expr" "$land" >"$root/m.json"; land="$root/m.json" ;;
    reg) jq -c "$jq_expr" "$reg" >"$root/m.json"; reg="$root/m.json" ;;
    truth) jq -c "$jq_expr" "$root/pre-truth.json" >"$root/m.json"; tr_args=(--feature-truth "$root/m.json") ;;
  esac
  run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-coverage "$cov" --feature-landings "$land" --feature-registry "$reg" "${tr_args[@]}" --out-dir "$dir"
  assert "neg $kind: $jq_expr" bash -c '[ "$1" = 1 ] && [ ! -e "$2/SHA256SUMS" ] && grep -qF "$3" <<<"$4"' _ "$rc" "$dir" "$needle" "$out"
}
neg_case cov '.root = "/pre"' "failed schema"
neg_case cov '.registry_writable = true' "failed schema"
neg_case cov '.report.schema_version = 2' "failed schema"
neg_case cov '.snapshot_head = ("f" * 40)' "snapshot_head"
neg_case cov '.registry_sha256 = ("1" * 64)' "registry_sha256"
neg_case cov '.features = []' "card id sets"
neg_case cov '.features += [.features[0]]' "failed schema"
neg_case cov '.report.consistency.invalid_paths = ["docs/bad//x.json"]' "failed schema"
neg_case cov '.report.unassociated_files = [{"path":"dir/","tracked":true,"size_bytes":0,"reason":"x","evidence":[],"suggested_features":[]}]' "failed schema"
for bad_excl in "/" ".git//" "./.git/" "../target/"; do
  neg_case cov ".report.excluded_files = [{\"path\":\"$bad_excl\",\"rule_id\":\"r\",\"category\":\"vcs\",\"reason\":\"x\"}] | .report.counts.total_seen = 3 | .report.counts.explicit_exclusions = 1" "failed schema"
done
neg_case land '.cards["cap-a"][0].extra = 1' "failed schema validation"
neg_case land '.cards["cap-a"][0].pr = 0' "failed schema validation"
neg_case land '.cards["cap-a"][0].sha |= ascii_upcase' "failed schema validation"
neg_case land '.head = "abc1234"' "failed schema validation"
neg_case land '.registry_sha256 = ("0" * 64)' "registry_sha256"
neg_case land '.deliverables["cap-a"] = ["crates/tampered.rs"]' "deliverables do not match"
neg_case land '.deliverables["cap-a"] = ["z.rs", "a.rs"]' "failed schema validation"
neg_case land '.deliverables["cap-a"] = ["/etc/passwd"]' "failed schema validation"
neg_case land '.deliverables["cap-a"] = ["../escape.rs"]' "failed schema validation"
neg_case land '.deliverables["cap-a"] = ["src/lib.rs/"]' "failed schema validation"
neg_case land '.deliverables["cap-a"] = ["src//lib.rs"]' "failed schema validation"
neg_case reg '.features[0].files = ["./src/lib.rs"]' "staged registry.json failed schema validation"
neg_case reg '.features[0].files = ["src/lib.rs/"]' "staged registry.json failed schema validation"
neg_case reg '.features[0].files = ["src//lib.rs"]' "staged registry.json failed schema validation"
neg_case reg '.features[0].files = null' "staged registry.json failed schema validation"
neg_case reg '.features[0].files = ["src/a\u0001b.rs"]' "staged registry.json failed schema validation"
neg_case reg '.features += [.features[0]]' "staged registry.json failed schema validation"
neg_case truth '.snapshot_head = ("f" * 40)' "feature-truth.json snapshot_head"
neg_case truth '.registry_sha256 = ("1" * 64)' "feature-truth.json registry_sha256"
neg_case truth '.snapshot_head = "bad"' "feature-truth.json failed schema validation"
neg_case truth 'del(.production_tree.excluded_test_edges)' "feature-truth.json failed schema validation"

# R5 valid excluded_files sentinels (.git/, target/) + real repo registry check
jq -c '.report.excluded_files = [{"path":".git/","rule_id":"g","category":"vcs","reason":"git"},{"path":"target/","rule_id":"t","category":"build-output","reason":"t"}] | .report.counts.total_seen = 4 | .report.counts.explicit_exclusions = 2' "$root/pre-cov.json" >"$root/cov-excl.json"
out_ex="$root/out-excl"
run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-coverage "$root/cov-excl.json" --feature-landings "$root/pre-land.json" --feature-registry "$cp_repo/docs/feature-map/registry.json" --out-dir "$out_ex"
assert "R5 excluded_files .git/ & target/ accepted" bash -c '[ "$1" = 0 ] && (cd "$2" && sha256sum -c SHA256SUMS >/dev/null 2>&1)' _ "$rc" "$out_ex"

real_reg="$here/../docs/feature-map/registry.json"
assert "committed docs/feature-map/registry.json passes strict path/id gate" jq -e '
  def ok_p: type == "string" and length > 0 and (test("[[:cntrl:]]") | not) and (startswith("/") | not) and (contains("\\") | not) and (test("^[A-Za-z]:") | not) and (split("/") | all(. != "" and . != "." and . != ".."));
  (.features | type == "array") and (([.features[].id] | length) == ([.features[].id] | unique | length)) and (.features | all(.[]; (has("files") | not) or (.files | type == "array" and all(.[]; ok_p))))
' "$real_reg" >/dev/null

# 6. Native spawn ops upgrade --role control-plane integration + tamper check
spawn_bin="${SPAWN_BIN:-}"
if [ -z "$spawn_bin" ]; then
  for _cand in "${CARGO_TARGET_DIR:-}/debug/spawn" "$here/../target/debug/spawn" "$(command -v spawn 2>/dev/null || true)"; do
    if [ -n "$_cand" ] && [ -x "$_cand" ]; then spawn_bin=$_cand; break; fi
  done
fi
if [ -n "$spawn_bin" ] && [ -x "$spawn_bin" ]; then
  rsi_cp="$root/rsi-cp"; cp_units="$root/cp-units"
  mkdir -p "$rsi_cp/releases/v1-cp" "$rsi_cp/bin" "$cp_units"
  cp -a "$out_cp/." "$rsi_cp/releases/v1-cp/"
  set +e; out=$(SPAWN_RSI_DIR="$rsi_cp" SPAWN_UNIT_DIR="$cp_units" "$spawn_bin" ops upgrade --role control-plane --version v1-cp --rsi-dir "$rsi_cp" --allow-no-active-units 2>&1); rc=$?; set -e
  assert "self-upgrade accepts control-plane release & installs drop-ins" bash -c '
    [ "$1" = 0 ] && cmp -s "$2/current/feature-landings.json" "$3/feature-landings.json" \
    && [ -f "$2/current/feature-coverage.json" ] && [ -L "$2/bin/spawn" ] && [ ! -e "$2/bin/feature-coverage.json" ] \
    && grep -qxF "Environment=SPAWN_FEATURE_COVERAGE_SNAPSHOT=$2/current/feature-coverage.json" "$4/spawn-serve.service.d/50-feature-coverage-snapshot.conf"
  ' _ "$rc" "$rsi_cp" "$out_cp" "$cp_units"
  echo tamper >>"$rsi_cp/releases/v1-cp/feature-coverage.json"
  set +e; out=$(SPAWN_RSI_DIR="$rsi_cp" SPAWN_UNIT_DIR="$cp_units" "$spawn_bin" ops upgrade --role control-plane --version v1-cp --rsi-dir "$rsi_cp" --allow-no-active-units 2>&1); rc=$?; set -e
  assert "self-upgrade refuses tampered feature-coverage.json" test "$rc" = 1
fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" = 0 ]
