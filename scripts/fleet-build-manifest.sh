#!/usr/bin/env bash
# Build & verify Spawn release artifacts for managed nodes (--mode node|full ->
# release.manifest) or control-plane (--mode control-plane -> SHA256SUMS).
# Validates feature-map registry/coverage/landings/truth schemas and bindings.
# Exit codes: 0 built, 1 refused, 2 usage.
set -euo pipefail

if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 4 ]; }; then
  echo "fleet-build-manifest: bash >= 4.4 is required" >&2
  exit 1
fi

prog=fleet-build-manifest
say() { printf '%s: %s\n' "$prog" "$*"; }
warn() { printf '%s: %s\n' "$prog" "$*" >&2; }
die() { warn "refused: $*"; exit 1; }
die_usage() { warn "$*"; exit 2; }
usage() { sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2; exit 2; }

mode=node
spawn_sha="" node_sha="" bin_dir="" web_dir="" out_dir="" artifacts_url=""
feature_root="" feature_registry="" feature_coverage="" feature_landings="" feature_truth=""
spawn_bin="" scanned_at_ms=""

need_arg() { [ "$#" -ge 2 ] && [ -n "$2" ] || die_usage "$1 needs a value"; }
while [ "$#" -gt 0 ]; do
  case "$1" in
    --spawn-sha) need_arg "$@"; spawn_sha=$2; shift ;;
    --node-sha) need_arg "$@"; node_sha=$2; shift ;;
    --bin-dir) need_arg "$@"; bin_dir=$2; shift ;;
    --web-dir) need_arg "$@"; web_dir=$2; shift ;;
    --out-dir) need_arg "$@"; out_dir=$2; shift ;;
    --artifacts-url) need_arg "$@"; artifacts_url=$2; shift ;;
    --feature-root) need_arg "$@"; feature_root=$2; shift ;;
    --feature-registry) need_arg "$@"; feature_registry=$2; shift ;;
    --feature-coverage) need_arg "$@"; feature_coverage=$2; shift ;;
    --feature-landings) need_arg "$@"; feature_landings=$2; shift ;;
    --feature-truth) need_arg "$@"; feature_truth=$2; shift ;;
    --spawn-bin) need_arg "$@"; spawn_bin=$2; shift ;;
    --scanned-at-ms) need_arg "$@"; scanned_at_ms=$2; shift ;;
    --mode) need_arg "$@"; mode=$2; shift ;;
    -h | --help) usage ;;
    *) die_usage "unknown argument: $1" ;;
  esac
  shift
done

case "$mode" in node | full | control-plane) ;; *) die_usage "--mode must be node, full, or control-plane" ;; esac
[ -n "$bin_dir" ] || die_usage "give --bin-dir"
[ -n "$out_dir" ] || die_usage "give --out-dir"

if [ "$mode" = control-plane ]; then
  [ -n "$web_dir" ] || die_usage "--mode control-plane needs --web-dir"
  [ -z "$artifacts_url" ] || die_usage "--artifacts-url is not used with --mode control-plane"
  [ -n "$feature_root" ] || [ -n "$feature_coverage" ] ||
    die_usage "--mode control-plane needs --feature-root or --feature-coverage + --feature-registry"
  [ -z "$feature_coverage" ] || [ -n "$feature_registry" ] || die_usage "--feature-coverage requires --feature-registry"
else
  [ -n "$spawn_sha" ] && [ -n "$node_sha" ] || die_usage "give both --spawn-sha and --node-sha"
  if [ "$mode" = full ]; then
    [ -n "$web_dir" ] || die_usage "--mode full needs --web-dir"
    [ -z "$feature_coverage" ] || [ -n "$feature_registry" ] || die_usage "--feature-coverage requires --feature-registry"
  else
    [ -z "$web_dir" ] || die_usage "--web-dir is only used with --mode full or control-plane"
    [ -z "$feature_root$feature_registry$feature_coverage$feature_landings$spawn_bin" ] ||
      die_usage "--feature-* and --spawn-bin are not used with --mode node"
  fi
fi
[ -z "$feature_coverage" ] || [ -n "$feature_landings" ] || die_usage "--feature-coverage requires --feature-landings"
[ -z "$feature_landings" ] || [ -n "$feature_coverage" ] || die_usage "--feature-landings goes with --feature-coverage"
[ -z "$feature_truth" ] || [ -n "$feature_coverage" ] || die_usage "--feature-truth goes with --feature-coverage"
[ -z "$scanned_at_ms" ] || [[ "$scanned_at_ms" =~ ^[0-9]+$ ]] || die_usage "--scanned-at-ms must be a non-negative integer"
[ -z "$spawn_sha" ] || [[ "$spawn_sha" =~ ^[0-9a-f]{40}$ ]] || die "spawn sha is not 40 lowercase hex"
[ -z "$node_sha" ] || [[ "$node_sha" =~ ^[0-9a-f]{40}$ ]] || die "node sha is not 40 lowercase hex"
if [ -n "$artifacts_url" ]; then
  [[ "$artifacts_url" =~ ^https?://[^[:space:]]+$ ]] || die "--artifacts-url is not an http(s) URL without spaces"
  case "$artifacts_url" in *\?* | *\#*) die "--artifacts-url must not carry a query string or fragment" ;; esac
  authority=${artifacts_url#*://}; authority=${authority%%/*}
  case "$authority" in *@*) die "--artifacts-url must not carry userinfo" ;; esac
  [ -n "$authority" ] || die "--artifacts-url has no host"
fi
[ -d "$bin_dir" ] || die "--bin-dir not found: $bin_dir"
[ "$mode" = node ] || [ -d "$web_dir" ] || die "--web-dir not found: $web_dir"

want_features=0
if [ "$mode" = control-plane ] || [ -n "$feature_root$feature_coverage$feature_registry" ]; then
  want_features=1
  command -v jq >/dev/null 2>&1 || die "jq is required when staging feature coverage artifacts"
  if [ -n "$feature_root" ]; then
    [ -d "$feature_root" ] || die "--feature-root not found: $feature_root"
    [ -n "$feature_registry" ] || feature_registry="$feature_root/docs/feature-map/registry.json"
  fi
  [ -n "$feature_registry" ] || die "missing feature registry path"
  [ -f "$feature_registry" ] && [ -s "$feature_registry" ] || die "feature registry missing or empty: $feature_registry"
  if [ -n "$feature_coverage" ]; then
    [ -f "$feature_coverage" ] && [ -s "$feature_coverage" ] || die "feature coverage missing or empty: $feature_coverage"
    [ -f "$feature_landings" ] && [ -s "$feature_landings" ] || die "feature landings missing or empty: $feature_landings"
    [ -z "$feature_truth" ] || { [ -f "$feature_truth" ] && [ -s "$feature_truth" ]; } || die "feature truth missing or empty: $feature_truth"
  else
    snap_bin=${spawn_bin:-$bin_dir/spawn}
    [ -x "$snap_bin" ] || die "spawn binary for coverage snapshot not executable: $snap_bin"
  fi
fi

if [ "$mode" = control-plane ]; then
  binaries=(spawn spawn-node-gateway)
  for name in "${binaries[@]}"; do [ -f "$bin_dir/$name" ] || die "binary missing: $bin_dir/$name"; done
  [ ! -f "$bin_dir/spawn-hc" ] || binaries+=(spawn-hc)
else
  binaries=(spawn-node)
  [ "$mode" != full ] || binaries+=(spawn spawn-hc)
  for name in "${binaries[@]}"; do [ -f "$bin_dir/$name" ] || die "binary missing: $bin_dir/$name"; done
fi
[ "$mode" = node ] || [ -n "$(ls -A -- "$web_dir")" ] || die "--web-dir is empty: $web_dir"

if command -v sha256sum >/dev/null 2>&1; then sha256_of() { sha256sum -- "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then sha256_of() { shasum -a 256 -- "$1" | cut -d' ' -f1; }
else die "neither sha256sum nor shasum is installed"
fi

mkdir -p -- "$out_dir"
out_dir=$(cd -- "$out_dir" && pwd -P)
[ "$out_dir" != "$(cd -- "$bin_dir" && pwd -P)" ] || die "--out-dir must differ from --bin-dir"
manifest="$out_dir/release.manifest"
sums_file="$out_dir/SHA256SUMS"
rm -f -- "$manifest" "$manifest.tmp" "$sums_file" "$sums_file.tmp"

artifacts=()
for name in "${binaries[@]}"; do
  rm -f -- "$out_dir/$name.tmp"
  cp -- "$bin_dir/$name" "$out_dir/$name.tmp" || die "could not copy $bin_dir/$name"
  chmod 0755 "$out_dir/$name.tmp"
  mv -f -- "$out_dir/$name.tmp" "$out_dir/$name"
  artifacts+=("$name")
  say "staged $name"
done
if [ "$mode" != node ]; then
  tar_opts=()
  if tar --version 2>/dev/null | grep -q 'GNU tar'; then
    tar_opts=(--sort=name --owner=0 --group=0 --numeric-owner --mtime=@0)
  fi
  rm -f -- "$out_dir/web.tar.gz.tmp"
  tar -c "${tar_opts[@]}" -C "$web_dir" -f - . | gzip -n -9 > "$out_dir/web.tar.gz.tmp" || die "could not pack $web_dir"
  mv -f -- "$out_dir/web.tar.gz.tmp" "$out_dir/web.tar.gz"
  artifacts+=(web.tar.gz)
  say "staged web.tar.gz"
fi

JQ_DEFS='
  def is_str: type == "string";
  def is_nonempty_str: is_str and (gsub("^[[:space:]]+|[[:space:]]+$"; "") | length > 0);
  def is_str_array: type == "array" and all(.[]; is_str);
  def is_int: type == "number" and floor == .;
  def is_nonneg_int: is_int and . >= 0;
  def is_commit: is_str and test("^([0-9a-f]{40}|[0-9a-f]{64})$");
  def is_sha256: is_str and test("^[0-9a-f]{64}$");
  def is_clean_rel_path:
    is_str and length > 0 and (test("[[:cntrl:]]") | not) and (startswith("/") | not)
    and (contains("\\") | not) and (test("^[A-Za-z]:") | not)
    and (split("/") | all(. != "" and . != "." and . != ".."));
  def is_rel_path: is_nonempty_str and is_clean_rel_path;
  def is_excluded_path: is_nonempty_str and (sub("/$"; "") | is_clean_rel_path);
  def is_valid_kind: . == "domain" or . == "capability" or . == "initiative" or . == "slice" or . == "research-initiative" or . == "subsystem";
  def is_valid_boundary:
    type == "object" and (.project_name | is_nonempty_str) and (.description | is_str)
    and (.included_categories | is_str_array)
    and (.exclusions | type == "array" and all(.[];
      type == "object" and (.id | is_nonempty_str) and (.pattern | is_nonempty_str)
      and (.category | is_nonempty_str) and (.reason | is_str)));
'

validate_feature_registry_json() {
  jq -e "$JQ_DEFS"'
    type == "object" and .schema_version == 1 and (.initiative_id | is_nonempty_str)
    and (.boundary | is_valid_boundary)
    and (.features | type == "array" and all(.[];
      type == "object" and (.id | is_nonempty_str) and (.title | is_str) and (.kind | is_valid_kind)
      and (.summary | is_str) and ((has("files") | not) or (.files | type == "array" and all(.[]; is_clean_rel_path)))))
    and (([.features[].id] | length) == ([.features[].id] | unique | length))
  ' "$1" >/dev/null 2>&1
}

validate_feature_coverage_json() {
  jq -e "$JQ_DEFS"'
    type == "object" and .root == "." and .registry_path == "docs/feature-map/registry.json"
    and .registry_writable == false and (.read_only_reason | is_nonempty_str)
    and (.report | type == "object" and .schema_version == 1 and (.scanned_at_ms | is_int)
      and (.initiative_id | is_nonempty_str) and (.boundary | is_valid_boundary)
      and (.counts | type == "object" and (.total_seen | is_nonneg_int) and (.in_scope | is_nonneg_int)
        and (.covered | is_nonneg_int) and (.unassociated_wild | is_nonneg_int) and (.stale_references | is_nonneg_int)
        and (.explicit_exclusions | is_nonneg_int) and (.multi_feature_files | is_nonneg_int)
        and (.orphan_features | is_nonneg_int) and (.invalid_relations | is_nonneg_int))
      and (.unassociated_files | type == "array" and all(.[];
        type == "object" and (.path | is_rel_path) and (.tracked | type == "boolean") and (.size_bytes | is_nonneg_int)
        and (.reason | is_str) and (.evidence | is_str_array) and (.suggested_features | is_str_array)))
      and (.stale_references | type == "array" and all(.[];
        type == "object" and (.path | is_rel_path) and (.referencing_features | is_str_array) and (.rename_candidates | is_str_array)))
      and (.excluded_files | type == "array" and all(.[];
        type == "object" and (.path | is_excluded_path) and (.rule_id | is_nonempty_str) and (.category | is_nonempty_str) and (.reason | is_str)))
      and (.bidirectional_index | type == "object"
        and (.feature_to_files | type == "object" and (to_entries | all(.[]; .value | type == "array" and all(.[]; is_rel_path))))
        and (.file_to_features | type == "object" and (to_entries | all(.[]; (.key | is_rel_path) and (.value | is_str_array)))))
      and (.consistency | type == "object" and (.orphan_features | is_str_array) and (.dangling_relations | is_str_array)
        and (.self_links | is_str_array) and (.cycle_errors | is_str_array) and (.duplicate_feature_ids | is_str_array)
        and (.invalid_paths | type == "array" and length == 0)))
    and (.features | type == "array" and all(.[];
      type == "object" and (.id | is_nonempty_str) and (.title | is_str) and (.kind | is_valid_kind)
      and (.parent == null or (.parent | is_str)) and (.summary | is_str) and (.status_note == null or (.status_note | is_str))
      and (.file_count | is_nonneg_int)
      and ((.relations == null) or (.relations | type == "array" and all(.[]; type == "object" and (.target | is_nonempty_str) and (.kind | is_nonempty_str))))
      and ((.provenance == null) or (.provenance | type == "object"))))
    and (([.features[].id] | length) == ([.features[].id] | unique | length))
    and (.snapshot_head | is_commit) and (.registry_sha256 | is_sha256)
  ' "$1" >/dev/null 2>&1
}

validate_feature_landings_json() {
  jq -e "$JQ_DEFS"'
    def is_canonical_path_list: type == "array" and all(.[]; is_clean_rel_path) and (length == (unique | length)) and (. == sort);
    type == "object" and (keys == ["cards", "deliverables", "head", "registry_sha256", "schema_version"])
    and .schema_version == 1 and (.head | is_commit) and (.registry_sha256 | is_sha256)
    and (.cards | type == "object" and all(.[]; type == "array" and all(.[];
      type == "object" and (keys == ["at_ms", "pr", "sha"]) and (.sha | is_commit) and (.at_ms | is_int)
      and (.pr == null or (.pr | is_int and . > 0)))))
    and (.deliverables | type == "object") and ((.deliverables | keys) == (.cards | keys))
    and (.deliverables | all(.[]; is_canonical_path_list))
  ' "$1" >/dev/null 2>&1
}

validate_feature_truth_json() {
  jq -e "$JQ_DEFS"'
    type == "object" and (.schema_version | type == "number") and (.project | is_str and length > 0)
    and (.today | is_str and test("^[0-9]{4}-[0-9]{2}-[0-9]{2}$"))
    and (.counts | type == "object" and (.by_code | type == "object")) and (.findings | type == "array")
    and (.purity | type == "object" and (.clean | type == "boolean") and (.counts | type == "object"))
    and (.graph | type == "object" and (.units | type == "number") and (.files | type == "number") and (.edges | type == "number"))
    and (.production_tree | type == "object" and (.excluded_test_edges | type == "number"))
    and (.snapshot_head | is_commit) and (.registry_sha256 | is_sha256)
  ' "$1" >/dev/null 2>&1
}

validate_feature_artifacts_consistent() {
  local reg_file=$1 cov_file=$2 landings_file=$3 truth_file=${4:-}
  local reg_sha cov_sha land_sha cov_head land_head
  reg_sha=$(sha256_of "$reg_file")
  cov_sha=$(jq -r '.registry_sha256' "$cov_file")
  land_sha=$(jq -r '.registry_sha256' "$landings_file")
  [ "$cov_sha" = "$reg_sha" ] || { warn "feature binding: coverage registry_sha256 $cov_sha != registry.json $reg_sha"; return 1; }
  [ "$land_sha" = "$reg_sha" ] || { warn "feature binding: landings registry_sha256 $land_sha != registry.json $reg_sha"; return 1; }
  cov_head=$(jq -r '.snapshot_head' "$cov_file")
  land_head=$(jq -r '.head' "$landings_file")
  [ "$cov_head" = "$land_head" ] || { warn "feature binding: coverage snapshot_head $cov_head != landings head $land_head"; return 1; }
  if [ -n "$truth_file" ]; then
    local truth_sha truth_head
    truth_sha=$(jq -r '.registry_sha256' "$truth_file")
    truth_head=$(jq -r '.snapshot_head' "$truth_file")
    [ "$truth_sha" = "$reg_sha" ] || { warn "feature binding: feature-truth.json registry_sha256 $truth_sha != $reg_sha"; return 1; }
    [ "$truth_head" = "$cov_head" ] || { warn "feature binding: feature-truth.json snapshot_head $truth_head != $cov_head"; return 1; }
  fi
  local reg_ids cov_ids card_ids deliv_ids
  reg_ids=$(jq -r '.features[].id' "$reg_file" | LC_ALL=C sort -u)
  cov_ids=$(jq -r '.features[].id' "$cov_file" | LC_ALL=C sort -u)
  card_ids=$(jq -r '.cards | keys[]' "$landings_file" | LC_ALL=C sort -u)
  deliv_ids=$(jq -r '.deliverables | keys[]' "$landings_file" | LC_ALL=C sort -u)
  if [ "$reg_ids" != "$cov_ids" ] || [ "$reg_ids" != "$card_ids" ] || [ "$reg_ids" != "$deliv_ids" ]; then
    warn "feature binding: card id sets differ across registry/coverage/landings(cards)/landings(deliverables)"
    return 1
  fi
  jq -e "$JQ_DEFS"'[.features[] | ((has("files") | not) or (.files | type == "array" and all(.[]; is_clean_rel_path)))] | all' "$reg_file" >/dev/null 2>&1 || {
    warn "feature binding: registry.json feature files must be clean canonical repository-relative paths"
    return 1
  }
  local expected_deliverables
  expected_deliverables=$(jq -c '
    def is_doc: startswith("docs/") or ((split("/") | last) | test("^.+\\.(md|txt)$"));
    .features | map({key: .id, value: (
      (if has("files") then .files else [] end) as $all
      | ([$all[] | select(length > 0)]) as $paths
      | ([$paths[] | select(is_doc | not)]) as $code
      | (if ($code | length) > 0 then $code else $paths end) | unique | sort
    )}) | from_entries
  ' "$reg_file")
  jq -e --argjson expected "$expected_deliverables" '$expected == .deliverables' "$landings_file" >/dev/null 2>&1 || {
    warn "feature binding: landings deliverables do not match the registry canonical sets"
    return 1
  }
}

if [ "$want_features" = 1 ]; then
  cov_tmp="$out_dir/feature-coverage.json.tmp"
  cov_raw="$out_dir/feature-coverage.json.raw"
  land_tmp="$out_dir/feature-landings.json.tmp"
  truth_tmp="$out_dir/feature-truth.json.tmp"
  reg_tmp="$out_dir/registry.json.tmp"
  truth_present=0
  fail_feat() { rm -f -- "$reg_tmp" "$cov_tmp" "$cov_raw" "$land_tmp" "$truth_tmp"; die "$*"; }

  rm -f -- "$reg_tmp" "$cov_tmp" "$cov_raw" "$land_tmp" "$truth_tmp"
  cp -- "$feature_registry" "$reg_tmp" || die "could not copy $feature_registry"
  chmod 0644 "$reg_tmp"
  [ -s "$reg_tmp" ] || fail_feat "staged registry.json is empty"
  validate_feature_registry_json "$reg_tmp" || fail_feat "staged registry.json failed schema validation: $feature_registry"
  mv -f -- "$reg_tmp" "$out_dir/registry.json"
  artifacts+=(registry.json)
  say "staged registry.json"

  if [ -n "$feature_coverage" ]; then
    cp -- "$feature_coverage" "$cov_tmp" || die "could not copy $feature_coverage"
    cp -- "$feature_landings" "$land_tmp" || die "could not copy $feature_landings"
    if [ -n "$feature_truth" ]; then
      cp -- "$feature_truth" "$truth_tmp" || die "could not copy $feature_truth"
      truth_present=1
    fi
  else
    abs_feature_root=$(cd -- "$feature_root" && pwd -P)
    abs_feature_registry="$(cd -- "$(dirname -- "$feature_registry")" && pwd -P)/$(basename -- "$feature_registry")"
    case "$snap_bin" in
      */*) abs_snap_bin="$(cd -- "$(dirname -- "$snap_bin")" && pwd -P)/$(basename -- "$snap_bin")" ;;
      *) abs_snap_bin=$snap_bin ;;
    esac
    scan_reg=$abs_feature_registry
    if [ "${abs_feature_registry#"$abs_feature_root/"}" != "$abs_feature_registry" ]; then
      scan_reg=${abs_feature_registry#"$abs_feature_root/"}
    fi
    (cd -- "$abs_feature_root" && "$abs_snap_bin" features scan --root . --registry "$scan_reg" --snapshot --out "$cov_raw") & scan_pid=$!
    (cd -- "$abs_feature_root" && "$abs_snap_bin" features landings --root . --registry "$scan_reg" --out "$land_tmp") & landings_pid=$!
    (cd -- "$abs_feature_root" && "$abs_snap_bin" features truth --root . --registry "$scan_reg" --out "$truth_tmp") & truth_pid=$!
    scan_rc=0 landings_rc=0 truth_rc=0
    wait "$scan_pid" || scan_rc=$?
    wait "$landings_pid" || landings_rc=$?
    wait "$truth_pid" || truth_rc=$?
    [ "$scan_rc" -eq 0 ] || fail_feat "failed to generate feature-coverage.json via $snap_bin features scan --snapshot"
    [ "$landings_rc" -eq 0 ] || fail_feat "failed to generate feature-landings.json (the feature root must be a full git clone)"
    [ "$truth_rc" -eq 0 ] || fail_feat "failed to generate feature-truth.json (the feature root must be a git checkout with a 40-hex HEAD)"
    truth_present=1
    jq_norm='.root = "." | .registry_path = "docs/feature-map/registry.json"'
    if [ -n "$scanned_at_ms" ]; then
      jq -c --argjson ts "$scanned_at_ms" "$jq_norm | .report.scanned_at_ms = \$ts" "$cov_raw" > "$cov_tmp" ||
        fail_feat "failed to normalize generated feature-coverage.json portable metadata"
    else
      jq -c "$jq_norm" "$cov_raw" > "$cov_tmp" || fail_feat "failed to normalize generated feature-coverage.json portable metadata"
    fi
    rm -f -- "$cov_raw"
  fi

  chmod 0644 "$cov_tmp" "$land_tmp"
  [ -s "$cov_tmp" ] || fail_feat "staged feature-coverage.json is empty"
  validate_feature_coverage_json "$cov_tmp" || fail_feat "staged feature-coverage.json failed schema/portable-path validation"
  [ -s "$land_tmp" ] || fail_feat "staged feature-landings.json is empty"
  validate_feature_landings_json "$land_tmp" || fail_feat "staged feature-landings.json failed schema validation"
  truth_binding_arg=""
  if [ "$truth_present" -eq 1 ]; then
    chmod 0644 "$truth_tmp"
    [ -s "$truth_tmp" ] || fail_feat "staged feature-truth.json is empty"
    validate_feature_truth_json "$truth_tmp" || fail_feat "staged feature-truth.json failed schema validation"
    truth_binding_arg="$truth_tmp"
  fi
  validate_feature_artifacts_consistent "$out_dir/registry.json" "$cov_tmp" "$land_tmp" "$truth_binding_arg" ||
    fail_feat "feature artifacts cross-artifact consistency failed"

  mv -f -- "$cov_tmp" "$out_dir/feature-coverage.json"
  mv -f -- "$land_tmp" "$out_dir/feature-landings.json"
  artifacts+=(feature-coverage.json feature-landings.json)
  say "staged feature-coverage.json"
  say "staged feature-landings.json"
  if [ "$truth_present" -eq 1 ]; then
    mv -f -- "$truth_tmp" "$out_dir/feature-truth.json"
    artifacts+=(feature-truth.json)
    say "staged feature-truth.json"
  fi
fi

declare -A sums=()
if [ "$mode" = control-plane ]; then
  mapfile -t index_list < <(printf '%s\n' "${artifacts[@]}" | LC_ALL=C sort)
  index_file="$sums_file"
else
  index_list=("${artifacts[@]}")
  index_file="$manifest"
fi
{
  if [ "$mode" != control-plane ]; then
    printf '# Spawn release manifest, read by scripts/fleet-sync-node.sh --manifest.\n'
    printf '# mode=%s\nspawn_sha=%s\nnode_sha=%s\nartifacts=%s\n' "$mode" "$spawn_sha" "$node_sha" "${artifacts_url:-$out_dir}"
  fi
  for name in "${index_list[@]}"; do
    sums[$name]=$(sha256_of "$out_dir/$name")
    printf '%s  %s\n' "${sums[$name]}" "$name"
  done
} > "$index_file.tmp"
for name in "${index_list[@]}"; do
  [ "$(sha256_of "$out_dir/$name")" = "${sums[$name]}" ] || { rm -f -- "$index_file.tmp"; die "$name changed while $index_file was written"; }
done
mv -f -- "$index_file.tmp" "$index_file"
for name in "${index_list[@]}"; do say "sha256 ${sums[$name]}  $name"; done
if [ "$mode" = control-plane ]; then say "wrote $sums_file (mode=$mode artifacts=${#index_list[@]})"
else say "wrote $manifest (mode=$mode spawn=$spawn_sha node=$node_sha)"
fi
