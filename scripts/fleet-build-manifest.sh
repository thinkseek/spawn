#!/usr/bin/env bash
# Build release artifacts:
#   - Managed nodes (scripts/fleet-sync-node.sh):
#       scripts/fleet-build-manifest.sh --spawn-sha <40 hex> --node-sha <40 hex> \
#           --bin-dir <dir> --out-dir <dir> [--web-dir <dir>] \
#           [--artifacts-url <http(s) url>] [--mode node|full] \
#           [--feature-root <dir>] [--feature-registry <file>] \
#           [--feature-coverage <file> --feature-landings <file> [--feature-truth <file>]] \
#           [--spawn-bin <path>]
#   - Control-plane self-upgrade release (deploy/self-upgrade.sh --role control-plane):
#       scripts/fleet-build-manifest.sh --mode control-plane --bin-dir <dir> \
#           --web-dir <dir> --out-dir <dir> \
#           (--feature-root <dir> | --feature-coverage <file> --feature-registry <file> \
#            --feature-landings <file> [--feature-truth <file>]) [--feature-registry <file>] \
#           [--spawn-bin <path>] [--scanned-at-ms <unix-ms>]
#
# Steps, each one stops the build on failure:
#   1. check the arguments: SHAs (when node|full) 40 lowercase hex, every input present;
#   2. stage the artifacts in --out-dir:
#      - node: spawn-node;
#      - full: spawn-node, spawn, spawn-hc, deterministic web.tar.gz (plus optional
#        feature-coverage.json + registry.json + feature-landings.json + feature-truth.json
#        when --feature-root or --feature-coverage given);
#      - control-plane: spawn, spawn-node-gateway, optional spawn-hc, web.tar.gz,
#        feature-coverage.json (0644), registry.json (0644), feature-landings.json (0644),
#        feature-truth.json (0644);
#      feature-landings.json lists each card's first-parent commits of main
#      (`spawn features landings`): --feature-root must then be a full clone, not
#      a shallow one; a prebuilt --feature-coverage comes with its prebuilt
#      --feature-landings, written the same way from the same commit;
#      feature-truth.json is the exact GET /api/features/truth payload
#      (`spawn features truth`) plus snapshot_head and registry_sha256; a
#      --feature-root build writes it itself from the same HEAD and registry; a
#      prebuilt --feature-truth is bound to the same head/digest chain; the
#      control-plane serve fails closed with 503 snapshot_truth_unavailable when
#      the sibling truth artifact is missing or its binding does not hold;
#   3. hash every staged artifact (SHA-256) and write <out-dir>/release.manifest
#      (node|full) or <out-dir>/SHA256SUMS (control-plane), atomic temp+rename;
#   4. hash the staged files again and compare them with the published checksums.
#
# Publish <out-dir> as it is (the manifest beside its artifacts), or upload
# the artifacts to --artifacts-url and serve the manifest from anywhere; a
# node then runs
#   scripts/fleet-sync-node.sh --manifest <url or path of release.manifest>
# and `--dry-run` there verifies a build without installing it.
#
# --artifacts-url is written into the manifest, which is meant to be
# published: one with userinfo (user:pass@), a query string or a fragment
# is refused, so no credential lands in it. This script holds and prints
# no secrets. It uses bash, coreutils, sha256sum or shasum, tar and gzip.
#
# Exit codes: 0 built, 1 refused (nothing published: the manifest is
# written last), 2 usage.

set -euo pipefail

if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 4 ]; }; then
  echo "fleet-build-manifest: bash >= 4.4 is required" >&2
  exit 1
fi

prog=fleet-build-manifest
say() { printf '%s: %s\n' "$prog" "$*"; }
warn() { printf '%s: %s\n' "$prog" "$*" >&2; }
die() { warn "refused: $*"; exit 1; }
usage() { sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2; exit 2; }

mode=node
spawn_sha=""
node_sha=""
bin_dir=""
web_dir=""
out_dir=""
artifacts_url=""
feature_root=""
feature_registry=""
feature_coverage=""
feature_landings=""
feature_truth=""
spawn_bin=""
scanned_at_ms=""

need_arg() { if [ "$#" -lt 2 ] || [ -z "$2" ]; then warn "$1 needs a value"; exit 2; fi; }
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
    *) warn "unknown argument: $1"; exit 2 ;;
  esac
  shift
done

case "$mode" in
  node | full | control-plane) ;;
  *) warn "--mode must be node, full, or control-plane"; exit 2 ;;
esac
[ -n "$bin_dir" ] || { warn "give --bin-dir"; exit 2; }
[ -n "$out_dir" ] || { warn "give --out-dir"; exit 2; }

if [ "$mode" = control-plane ]; then
  [ -n "$web_dir" ] || { warn "--mode control-plane needs --web-dir"; exit 2; }
  [ -z "$artifacts_url" ] || { warn "--artifacts-url is not used with --mode control-plane"; exit 2; }
  if [ -z "$feature_root" ] && [ -z "$feature_coverage" ]; then
    warn "--mode control-plane needs --feature-root or --feature-coverage + --feature-registry"
    exit 2
  fi
  if [ -n "$feature_coverage" ] && [ -z "$feature_registry" ]; then
    warn "--feature-coverage requires --feature-registry"
    exit 2
  fi
else
  if [ -z "$spawn_sha" ] || [ -z "$node_sha" ]; then
    warn "give both --spawn-sha and --node-sha"
    exit 2
  fi
  if [ "$mode" = full ]; then
    [ -n "$web_dir" ] || { warn "--mode full needs --web-dir"; exit 2; }
    if [ -n "$feature_coverage" ] && [ -z "$feature_registry" ]; then
      warn "--feature-coverage requires --feature-registry"
      exit 2
    fi
  else
    [ -z "$web_dir" ] || { warn "--web-dir is only used with --mode full or control-plane"; exit 2; }
    [ -z "$feature_root" ] && [ -z "$feature_registry" ] && [ -z "$feature_coverage" ] && [ -z "$feature_landings" ] && [ -z "$spawn_bin" ] || {
      warn "--feature-* and --spawn-bin are not used with --mode node"
      exit 2
    }
  fi
fi

# A prebuilt coverage snapshot ships with the landings of the same commit;
# a --feature-root build writes both itself.
if [ -n "$feature_coverage" ] && [ -z "$feature_landings" ]; then
  warn "--feature-coverage requires --feature-landings (spawn features landings, on the same commit)"
  exit 2
fi
if [ -n "$feature_landings" ] && [ -z "$feature_coverage" ]; then
  warn "--feature-landings goes with --feature-coverage (a --feature-root build writes its own)"
  exit 2
fi
# A prebuilt feature-truth.json ships with the prebuilt coverage/landings of
# the same commit; a --feature-root build generates its own truth via
# `spawn features truth`, so a supplied --feature-truth only belongs to the
# prebuilt --feature-coverage path.
if [ -n "$feature_truth" ] && [ -z "$feature_coverage" ]; then
  warn "--feature-truth goes with --feature-coverage (a --feature-root build writes its own feature-truth.json)"
  exit 2
fi

if [ -n "$scanned_at_ms" ]; then
  [[ "$scanned_at_ms" =~ ^[0-9]+$ ]] || { warn "--scanned-at-ms must be a non-negative integer"; exit 2; }
fi
if [ -n "$spawn_sha" ]; then
  [[ "$spawn_sha" =~ ^[0-9a-f]{40}$ ]] || die "spawn sha is not 40 lowercase hex"
fi
if [ -n "$node_sha" ]; then
  [[ "$node_sha" =~ ^[0-9a-f]{40}$ ]] || die "node sha is not 40 lowercase hex"
fi
if [ -n "$artifacts_url" ]; then
  [[ "$artifacts_url" =~ ^https?://[^[:space:]]+$ ]] || die "--artifacts-url is not an http(s) URL without spaces"
  case "$artifacts_url" in *\?* | *\#*) die "--artifacts-url must not carry a query string or fragment" ;; esac
  authority=${artifacts_url#*://}
  authority=${authority%%/*}
  case "$authority" in *@*) die "--artifacts-url must not carry userinfo" ;; esac
  [ -n "$authority" ] || die "--artifacts-url has no host"
fi
[ -d "$bin_dir" ] || die "--bin-dir not found: $bin_dir"
[ "$mode" = node ] || [ -d "$web_dir" ] || die "--web-dir not found: $web_dir"

want_features=0
if [ "$mode" = control-plane ] || [ -n "$feature_root" ] || [ -n "$feature_coverage" ] || [ -n "$feature_registry" ]; then
  want_features=1
  command -v jq >/dev/null 2>&1 || die "jq is required when staging feature coverage artifacts"
  if [ -n "$feature_root" ]; then
    [ -d "$feature_root" ] || die "--feature-root not found: $feature_root"
    [ -n "$feature_registry" ] || feature_registry="$feature_root/docs/feature-map/registry.json"
  fi
  [ -n "$feature_registry" ] || die "missing feature registry path (pass --feature-root or --feature-registry)"
  [ -f "$feature_registry" ] && [ -s "$feature_registry" ] || die "feature registry missing or empty: $feature_registry"
  if [ -n "$feature_coverage" ]; then
    [ -f "$feature_coverage" ] && [ -s "$feature_coverage" ] || die "feature coverage snapshot missing or empty: $feature_coverage"
    [ -f "$feature_landings" ] && [ -s "$feature_landings" ] || die "feature landings missing or empty: $feature_landings"
    if [ -n "$feature_truth" ]; then
      [ -f "$feature_truth" ] && [ -s "$feature_truth" ] || die "feature truth missing or empty: $feature_truth"
    fi
  else
    snap_bin=${spawn_bin:-$bin_dir/spawn}
    [ -x "$snap_bin" ] || die "spawn binary for coverage snapshot not executable: $snap_bin (pass --spawn-bin or --feature-coverage)"
  fi
fi

if [ "$mode" = control-plane ]; then
  binaries=(spawn spawn-node-gateway)
  for name in "${binaries[@]}"; do
    [ -f "$bin_dir/$name" ] || die "binary missing: $bin_dir/$name"
  done
  [ ! -f "$bin_dir/spawn-hc" ] || binaries+=(spawn-hc)
else
  binaries=(spawn-node)
  [ "$mode" = full ] && binaries+=(spawn spawn-hc)
  for name in "${binaries[@]}"; do
    [ -f "$bin_dir/$name" ] || die "binary missing: $bin_dir/$name"
  done
fi
if [ "$mode" != node ] && [ -z "$(ls -A -- "$web_dir")" ]; then
  die "--web-dir is empty: $web_dir"
fi

if command -v sha256sum >/dev/null 2>&1; then
  sha256_of() { sha256sum -- "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
  sha256_of() { shasum -a 256 -- "$1" | cut -d' ' -f1; }
else
  die "neither sha256sum nor shasum is installed"
fi

mkdir -p -- "$out_dir"
out_dir=$(cd -- "$out_dir" && pwd -P)
abs_bin=$(cd -- "$bin_dir" && pwd -P)
[ "$out_dir" != "$abs_bin" ] || die "--out-dir must differ from --bin-dir"
manifest="$out_dir/release.manifest"
sums_file="$out_dir/SHA256SUMS"
# Remove previous checksum index first so no half-built release can validate.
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
  # The web UI as fleet-sync-node.sh / self-upgrade.sh unpack it: contents at archive root.
  tar_opts=()
  if tar --version 2>/dev/null | grep -q 'GNU tar'; then
    tar_opts=(--sort=name --owner=0 --group=0 --numeric-owner --mtime=@0)
  fi
  rm -f -- "$out_dir/web.tar.gz.tmp"
  tar -c "${tar_opts[@]}" -C "$web_dir" -f - . | gzip -n -9 > "$out_dir/web.tar.gz.tmp" ||
    die "could not pack $web_dir"
  mv -f -- "$out_dir/web.tar.gz.tmp" "$out_dir/web.tar.gz"
  artifacts+=(web.tar.gz)
  say "staged web.tar.gz"
fi

validate_feature_registry_json() {
  local reg_file=$1
  jq -e '
    def is_str: type == "string";
    def is_nonempty_str: is_str and (gsub("^[[:space:]]+|[[:space:]]+$"; "") | length > 0);
    # Every registry files entry is checked EXACTLY as written against the
    # strict canonical repository grammar shared 1:1 with
    # feature_landings.rs::is_canonical_relative_path and
    # spawn-core::feature_coverage::normalize_repo_path. There is NO
    # leading-"./" stripping: a "./x" entry fails the "." segment rule, and
    # control characters (tab, newline, NUL, DEL, …) are refused.
    def is_clean_rel_path:
      type == "string" and length > 0
      and (test("[[:cntrl:]]") | not)
      and (startswith("/") | not)
      and (contains("\\") | not)
      and (test("^[A-Za-z]:") | not)
      and (split("/") | all(. != "" and . != "." and . != ".."));
    type == "object"
    and .schema_version == 1
    and (.initiative_id | is_nonempty_str)
    and (.boundary | type == "object")
    and (.boundary.project_name | is_nonempty_str)
    and (.boundary.description | is_str)
    and (.boundary.included_categories | type == "array" and all(.[]; is_str))
    and (.boundary.exclusions | type == "array" and all(.[];
          type == "object"
          and (.id | is_nonempty_str)
          and (.pattern | is_nonempty_str)
          and (.category | is_nonempty_str)
          and (.reason | is_str)))
    and (.features | type == "array" and all(.[];
          type == "object"
          and (.id | is_nonempty_str)
          and (.title | is_str)
          and (.kind == "domain" or .kind == "capability" or .kind == "initiative" or .kind == "slice" or .kind == "research-initiative" or .kind == "subsystem")
          and (.summary | is_str)
          # #[serde(default)] pub files: Vec<String> — omitted or an array of
          # strict paths is valid; "files": null is NOT coerced to [] and is
          # rejected.
          and ((has("files") | not) or (.files | type == "array" and all(.[]; is_clean_rel_path)))))
    # Feature ids must be unique (the Rust runtime rejects duplicates too).
    and ((.features | type == "array")
          and (([.features[].id] | length) == ([.features[].id] | unique | length)))
  ' "$reg_file" >/dev/null 2>&1
}

validate_feature_coverage_json() {
  local cov_file=$1
  jq -e '
    def is_str: type == "string";
    def is_nonempty_str: is_str and (gsub("^[[:space:]]+|[[:space:]]+$"; "") | length > 0);
    def is_str_array: type == "array" and all(.[]; is_str);
    def is_int: type == "number" and floor == .;
    def is_nonneg_int: is_int and . >= 0;
    def is_commit: type == "string" and test("^([0-9a-f]{40}|[0-9a-f]{64})$");
    def is_sha256: type == "string" and test("^[0-9a-f]{64}$");
    # Coverage report paths are scanner-canonical Git paths, so they must
    # already satisfy the same strict segment rule the Rust reader and the
    # landings validator enforce (no control characters, no empty/leading/
    # trailing "/" segment, no "."/".." segment, no Windows drive prefix or
    # backslash).
    def is_clean_rel_path:
      type == "string" and length > 0
      and (test("[[:cntrl:]]") | not)
      and (startswith("/") | not)
      and (contains("\\") | not)
      and (test("^[A-Za-z]:") | not)
      and (split("/") | all(. != "" and . != "." and . != ".."));
    def is_rel_path: is_nonempty_str and is_clean_rel_path;
    # Collapsed excluded directory sentinels (e.g. ".git/", "target/") carry a
    # single trailing "/" per spawn_core::feature_coverage::normalize_inventory_path;
    # strip at most one trailing "/" before checking is_clean_rel_path so "a//"
    # and "/" are still rejected while ".git/" passes.
    def is_excluded_path:
      is_nonempty_str and (sub("/$"; "") | is_clean_rel_path);
    def is_valid_kind:
      . == "domain" or . == "capability" or . == "initiative" or . == "slice" or . == "research-initiative" or . == "subsystem";
    def is_valid_boundary:
      type == "object"
      and (.project_name | is_nonempty_str)
      and (.description | is_str)
      and (.included_categories | is_str_array)
      and (.exclusions | type == "array" and all(.[];
            type == "object"
            and (.id | is_nonempty_str)
            and (.pattern | is_nonempty_str)
            and (.category | is_nonempty_str)
            and (.reason | is_str)));
    type == "object"
    and .root == "."
    and .registry_path == "docs/feature-map/registry.json"
    and .registry_writable == false
    and (.read_only_reason | is_nonempty_str)
    and (.report | type == "object")
    and .report.schema_version == 1
    and (.report.scanned_at_ms | is_int)
    and (.report.initiative_id | is_nonempty_str)
    and (.report.boundary | is_valid_boundary)
    and (.report.counts | type == "object"
          and (.total_seen | is_nonneg_int)
          and (.in_scope | is_nonneg_int)
          and (.covered | is_nonneg_int)
          and (.unassociated_wild | is_nonneg_int)
          and (.stale_references | is_nonneg_int)
          and (.explicit_exclusions | is_nonneg_int)
          and (.multi_feature_files | is_nonneg_int)
          and (.orphan_features | is_nonneg_int)
          and (.invalid_relations | is_nonneg_int))
    and (.report.unassociated_files | type == "array" and all(.[];
          type == "object"
          and (.path | is_rel_path)
          and (.tracked | type == "boolean")
          and (.size_bytes | is_nonneg_int)
          and (.reason | is_str)
          and (.evidence | is_str_array)
          and (.suggested_features | is_str_array)))
    and (.report.stale_references | type == "array" and all(.[];
          type == "object"
          and (.path | is_rel_path)
          and (.referencing_features | is_str_array)
          and (.rename_candidates | is_str_array)))
    and (.report.excluded_files | type == "array" and all(.[];
          type == "object"
          and (.path | is_excluded_path)
          and (.rule_id | is_nonempty_str)
          and (.category | is_nonempty_str)
          and (.reason | is_str)))
    and (.report.bidirectional_index | type == "object"
          and (.feature_to_files | type == "object" and (to_entries | all(.[]; (.value | type == "array" and all(.[]; is_rel_path)))))
          and (.file_to_features | type == "object" and (to_entries | all(.[]; (.key | is_rel_path) and (.value | is_str_array)))))
    and (.report.consistency | type == "object"
          and (.orphan_features | is_str_array)
          and (.dangling_relations | is_str_array)
          and (.self_links | is_str_array)
          and (.cycle_errors | is_str_array)
          and (.duplicate_feature_ids | is_str_array)
          # Fix A: the scanner-reported invalid-path list must be empty for a
          # release snapshot; a non-empty array (or wrong type) fails schema.
          and (.invalid_paths | type == "array" and length == 0))
    and (.features | type == "array" and all(.[];
          type == "object"
          and (.id | is_nonempty_str)
          and (.title | is_str)
          and (.kind | is_valid_kind)
          and (.parent == null or (.parent | is_str))
          and (.summary | is_str)
          and (.status_note == null or (.status_note | is_str))
          and (.file_count | is_nonneg_int)
          and ((.relations == null) or (.relations | type == "array" and all(.[]; type == "object" and (.target | is_nonempty_str) and (.kind | is_nonempty_str))))
          and ((.provenance == null) or (.provenance | type == "object"))))
    # Fix A: coverage feature ids must be unique (the Rust runtime rejects
    # duplicates too; set equality alone would collapse them).
    and (([.features[].id] | length) == ([.features[].id] | unique | length))
    # R2 release binding: the snapshot names the release commit and the
    # exact registry bytes; cross-artifact equality is checked by
    # validate_feature_artifacts_consistent.
    and (.snapshot_head | is_commit)
    and (.registry_sha256 | is_sha256)
  ' "$cov_file" >/dev/null 2>&1
}

# The format `spawn features landings` writes (crates/spawn-cli/src/feature_landings.rs):
# exactly these five top-level fields, commit ids of 40 or 64 lowercase hex,
# a pull request a positive integer or null, a registry SHA-256, and one
# strictly-sorted, deduplicated canonical deliverable list per card with
# the same key set as `cards`.
validate_feature_landings_json() {
  local landings_file=$1
  jq -e '
    def is_commit: type == "string" and test("^([0-9a-f]{40}|[0-9a-f]{64})$");
    def is_sha256: type == "string" and test("^[0-9a-f]{64}$");
    def is_int: type == "number" and . == floor;
    def is_clean_rel_path:
      type == "string" and length > 0
      and (test("[[:cntrl:]]") | not)
      and (startswith("/") | not)
      and (contains("\\") | not)
      and (test("^[A-Za-z]:") | not)
      and (split("/") | all(. != "" and . != "." and . != ".."));
    def is_canonical_path_list:
      type == "array"
      and all(.[]; is_clean_rel_path)
      and (length == (unique | length))
      and (. == sort);
    type == "object"
    and (keys == ["cards", "deliverables", "head", "registry_sha256", "schema_version"])
    and .schema_version == 1
    and (.head | is_commit)
    and (.registry_sha256 | is_sha256)
    and (.cards | type == "object" and all(.[];
          type == "array" and all(.[];
            type == "object"
            and (keys == ["at_ms", "pr", "sha"])
            and (.sha | is_commit)
            and (.at_ms | is_int)
            and (.pr == null or (.pr | is_int and . > 0)))))
    and (.deliverables | type == "object")
    and ((.deliverables | keys) == (.cards | keys))
    and (.deliverables | all(.[]; is_canonical_path_list))
  ' "$landings_file" >/dev/null 2>&1
}

# The format `spawn features truth` writes (crates/spawn-cli
# src/serve/feature_map/truth.rs::build_truth_payload plus the two release
# binding fields): the exact GET /api/features/truth payload — schema_version,
# project/today, counts, findings, purity, graph and production_tree — with
# the same snapshot_head commit id and registry_sha256 digest the coverage and
# landings artifacts carry. The runtime loader re-parses and re-binds these
# fields through pinned O_NOFOLLOW opens; this gate keeps a malformed truth
# artifact out of SHA256SUMS.
validate_feature_truth_json() {
  local truth_file=$1
  jq -e '
    def is_commit: type == "string" and test("^([0-9a-f]{40}|[0-9a-f]{64})$");
    def is_sha256: type == "string" and test("^[0-9a-f]{64}$");
    type == "object"
    and (.schema_version | type == "number")
    and (.project | type == "string" and length > 0)
    and (.today | type == "string" and test("^[0-9]{4}-[0-9]{2}-[0-9]{2}$"))
    and (.counts | type == "object" and (.by_code | type == "object"))
    and (.findings | type == "array")
    and (.purity | type == "object" and (.clean | type == "boolean") and (.counts | type == "object"))
    and (.graph | type == "object"
          and (.units | type == "number") and (.files | type == "number") and (.edges | type == "number"))
    and (.production_tree | type == "object" and (.excluded_test_edges | type == "number"))
    and (.snapshot_head | is_commit)
    and (.registry_sha256 | is_sha256)
  ' "$truth_file" >/dev/null 2>&1
}

# Cross-artifact binding for the release triple (and the optional truth
# artifact): the staged registry bytes, the coverage snapshot, the landings
# file and — when a feature-truth.json is staged — the truth payload must all
# carry the same registry SHA-256 and the same release head; the four card id
# sets (registry features, coverage features, landings cards, landings
# deliverables) must be identical; and each card's deliverable list must
# equal the canonical normalized set of its registry files (non-doc files
# win; docs only when the card lists no code; every path is already strict
# canonical — leading "./" is rejected, never stripped; sorted and
# deduplicated).
validate_feature_artifacts_consistent() {
  local reg_file=$1 cov_file=$2 landings_file=$3 truth_file=${4:-}
  local reg_sha cov_sha land_sha cov_head land_head
  reg_sha=$(sha256_of "$reg_file")
  cov_sha=$(jq -r '.registry_sha256' "$cov_file")
  land_sha=$(jq -r '.registry_sha256' "$landings_file")
  if [ "$cov_sha" != "$reg_sha" ]; then
    warn "feature binding: coverage registry_sha256 $cov_sha does not match staged registry.json sha256 $reg_sha"
    return 1
  fi
  if [ "$land_sha" != "$reg_sha" ]; then
    warn "feature binding: landings registry_sha256 $land_sha does not match staged registry.json sha256 $reg_sha"
    return 1
  fi
  cov_head=$(jq -r '.snapshot_head' "$cov_file")
  land_head=$(jq -r '.head' "$landings_file")
  if [ "$cov_head" != "$land_head" ]; then
    warn "feature binding: coverage snapshot_head $cov_head does not match landings head $land_head"
    return 1
  fi
  if [ -n "$truth_file" ]; then
    local truth_sha truth_head
    truth_sha=$(jq -r '.registry_sha256' "$truth_file")
    truth_head=$(jq -r '.snapshot_head' "$truth_file")
    if [ "$truth_sha" != "$reg_sha" ] || [ "$truth_sha" != "$cov_sha" ] || [ "$truth_sha" != "$land_sha" ]; then
      warn "feature binding: feature-truth.json registry_sha256 $truth_sha does not match registry/coverage/landings digest $reg_sha"
      return 1
    fi
    if [ "$truth_head" != "$cov_head" ] || [ "$truth_head" != "$land_head" ]; then
      warn "feature binding: feature-truth.json snapshot_head $truth_head does not match coverage snapshot_head/landings head $cov_head"
      return 1
    fi
  fi
  local reg_ids cov_ids card_ids deliv_ids
  reg_ids=$(jq -r '.features[].id' "$reg_file" | LC_ALL=C sort -u)
  cov_ids=$(jq -r '.features[].id' "$cov_file" | LC_ALL=C sort -u)
  card_ids=$(jq -r '.cards | keys[]' "$landings_file" | LC_ALL=C sort -u)
  deliv_ids=$(jq -r '.deliverables | keys[]' "$landings_file" | LC_ALL=C sort -u)
  if [ "$reg_ids" != "$cov_ids" ] || [ "$reg_ids" != "$card_ids" ] || [ "$reg_ids" != "$deliv_ids" ]; then
    warn "feature binding: card id sets differ across registry/coverage/landings(cards)/landings(deliverables)"
    warn "  registry:    $(printf '%s' "$reg_ids" | tr '\n' ' ')"
    warn "  coverage:    $(printf '%s' "$cov_ids" | tr '\n' ' ')"
    warn "  cards:       $(printf '%s' "$card_ids" | tr '\n' ' ')"
    warn "  deliverables:$(printf '%s' "$deliv_ids" | tr '\n' ' ')"
    return 1
  fi
  local expected_deliverables actual_deliverables
  # The canonical calculation below must apply the SAME strict segment rules
  # as feature_landings.rs and the schema validators: every declared registry
  # path is checked exactly as written (no leading-"./" stripping) and must
  # be a clean strict canonical relative repository path, and each feature's
  # files must be omitted or an array (null is rejected). The registry schema
  # gate rejects these upstream, but the consistency check stays fail-closed
  # on its own and pins the rule exactly where the canonical set is computed
  # (R4 Fix A/B parity).
  if ! jq -e '
    def is_clean_rel_path:
      type == "string" and length > 0
      and (test("[[:cntrl:]]") | not)
      and (startswith("/") | not)
      and (contains("\\") | not)
      and (test("^[A-Za-z]:") | not)
      and (split("/") | all(. != "" and . != "." and . != ".."));
    [.features[]
      | ((has("files") | not)
         or (.files | type == "array" and all(.[]; is_clean_rel_path)))]
    | all
  ' "$reg_file" >/dev/null 2>&1; then
    warn "feature binding: registry.json feature files must be omitted or an array of strict clean canonical repository-relative paths (reject files:null, control characters, empty, leading/trailing '/', repeated '//', '.'/'..' segments including a leading './', Windows drive prefix and backslash)"
    return 1
  fi
  expected_deliverables=$(jq -c '
    # Exact jq counterpart of Rust is_documentation_path
    # (Path::extension == "md" or "txt"): a docs/ prefix, or the FINAL path
    # segment matching an anchored ".md"/".txt" suffix. Rust treats a leading
    # dot as part of the file name, so ".md" and "dir/.md" are NOT docs while
    # "..md" and "README.md" are.
    def is_doc: startswith("docs/") or ((split("/") | last) | test("^.+\\.(md|txt)$"));
    .features
    | map({key: .id, value: (
        (if has("files") then .files else [] end) as $all
        | ([$all[] | select(length > 0)]) as $paths
        | ([$paths[] | select(is_doc | not)]) as $code
        | (if ($code | length) > 0 then $code else $paths end)
        | unique | sort
      )})
    | from_entries
  ' "$reg_file")
  actual_deliverables=$(jq -c '.deliverables' "$landings_file")
  if ! jq -e --argjson expected "$expected_deliverables" \
      '$expected == .deliverables' "$landings_file" >/dev/null 2>&1; then
    warn "feature binding: landings deliverables do not match the registry canonical sets"
    warn "  expected: $expected_deliverables"
    warn "  actual:   $actual_deliverables"
    return 1
  fi
  return 0
}

if [ "$want_features" = 1 ]; then
  truth_tmp="$out_dir/feature-truth.json.tmp"
  truth_present=0
  rm -f -- "$out_dir/registry.json.tmp" "$out_dir/feature-coverage.json.tmp" "$out_dir/feature-coverage.json.raw" \
    "$out_dir/feature-landings.json.tmp" "$truth_tmp"
  cp -- "$feature_registry" "$out_dir/registry.json.tmp" || die "could not copy $feature_registry"
  chmod 0644 "$out_dir/registry.json.tmp"
  [ -s "$out_dir/registry.json.tmp" ] || {
    rm -f -- "$out_dir/registry.json.tmp"
    die "staged registry.json is empty"
  }
  validate_feature_registry_json "$out_dir/registry.json.tmp" || {
    rm -f -- "$out_dir/registry.json.tmp"
    die "staged registry.json failed schema validation: $feature_registry"
  }
  mv -f -- "$out_dir/registry.json.tmp" "$out_dir/registry.json"
  artifacts+=(registry.json)
  say "staged registry.json"

  if [ -n "$feature_coverage" ]; then
    cp -- "$feature_coverage" "$out_dir/feature-coverage.json.tmp" || die "could not copy $feature_coverage"
    cp -- "$feature_landings" "$out_dir/feature-landings.json.tmp" || die "could not copy $feature_landings"
    if [ -n "$feature_truth" ]; then
      cp -- "$feature_truth" "$truth_tmp" || die "could not copy $feature_truth"
      truth_present=1
    fi
  else
    abs_feature_root=$(cd -- "$feature_root" && pwd -P)
    reg_dir=$(cd -- "$(dirname -- "$feature_registry")" && pwd -P)
    abs_feature_registry="$reg_dir/$(basename -- "$feature_registry")"
    case "$snap_bin" in
      */*)
        abs_snap_dir=$(cd -- "$(dirname -- "$snap_bin")" && pwd -P)
        abs_snap_bin="$abs_snap_dir/$(basename -- "$snap_bin")"
        ;;
      *)
        abs_snap_bin=$snap_bin
        ;;
    esac
    scan_reg=$abs_feature_registry
    if [ "${abs_feature_registry#"$abs_feature_root/"}" != "$abs_feature_registry" ]; then
      scan_reg=${abs_feature_registry#"$abs_feature_root/"}
    fi
    (
      cd -- "$abs_feature_root"
      "$abs_snap_bin" features scan --root . --registry "$scan_reg" --snapshot --out "$out_dir/feature-coverage.json.raw"
    ) &
    scan_pid=$!
    (
      cd -- "$abs_feature_root"
      "$abs_snap_bin" features landings --root . --registry "$scan_reg" --out "$out_dir/feature-landings.json.tmp"
    ) &
    landings_pid=$!
    (
      cd -- "$abs_feature_root"
      "$abs_snap_bin" features truth --root . --registry "$scan_reg" --out "$truth_tmp"
    ) &
    truth_pid=$!
    scan_rc=0
    landings_rc=0
    truth_rc=0
    wait "$scan_pid" || scan_rc=$?
    wait "$landings_pid" || landings_rc=$?
    wait "$truth_pid" || truth_rc=$?
    if [ "$scan_rc" -ne 0 ]; then
      rm -f -- "$out_dir/feature-coverage.json.raw" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
      die "failed to generate feature-coverage.json via $snap_bin features scan --snapshot"
    fi
    if [ "$landings_rc" -ne 0 ]; then
      rm -f -- "$out_dir/feature-coverage.json.raw" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
      die "failed to generate feature-landings.json via $snap_bin features landings (the feature root must be a full git clone)"
    fi
    if [ "$truth_rc" -ne 0 ]; then
      rm -f -- "$out_dir/feature-coverage.json.raw" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
      die "failed to generate feature-truth.json via $snap_bin features truth (the feature root must be a git checkout with a 40-hex HEAD)"
    fi
    truth_present=1
    if [ -n "$scanned_at_ms" ]; then
      jq -c --argjson ts "$scanned_at_ms" \
        '.root = "." | .registry_path = "docs/feature-map/registry.json" | .report.scanned_at_ms = $ts' \
        "$out_dir/feature-coverage.json.raw" > "$out_dir/feature-coverage.json.tmp" || {
        rm -f -- "$out_dir/feature-coverage.json.raw" "$out_dir/feature-coverage.json.tmp" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
        die "failed to normalize generated feature-coverage.json portable metadata"
      }
    else
      jq -c '.root = "." | .registry_path = "docs/feature-map/registry.json"' \
        "$out_dir/feature-coverage.json.raw" > "$out_dir/feature-coverage.json.tmp" || {
        rm -f -- "$out_dir/feature-coverage.json.raw" "$out_dir/feature-coverage.json.tmp" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
        die "failed to normalize generated feature-coverage.json portable metadata"
      }
    fi
    rm -f -- "$out_dir/feature-coverage.json.raw"
  fi
  chmod 0644 "$out_dir/feature-coverage.json.tmp"
  [ -s "$out_dir/feature-coverage.json.tmp" ] || {
    rm -f -- "$out_dir/feature-coverage.json.tmp" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
    die "staged feature-coverage.json is empty"
  }
  validate_feature_coverage_json "$out_dir/feature-coverage.json.tmp" || {
    rm -f -- "$out_dir/feature-coverage.json.tmp" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
    die "staged feature-coverage.json failed schema/portable-path validation (requires root=\".\", registry_path=\"docs/feature-map/registry.json\", registry_writable=false, complete report & features, snapshot_head and registry_sha256 binding)"
  }

  chmod 0644 "$out_dir/feature-landings.json.tmp"
  [ -s "$out_dir/feature-landings.json.tmp" ] || {
    rm -f -- "$out_dir/feature-coverage.json.tmp" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
    die "staged feature-landings.json is empty"
  }
  validate_feature_landings_json "$out_dir/feature-landings.json.tmp" || {
    rm -f -- "$out_dir/feature-coverage.json.tmp" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
    die "staged feature-landings.json failed schema validation (schema_version 1, head + registry_sha256 commits/digests, deliverables 1:1 with cards as sorted clean relative paths, cards of {sha, at_ms, pr})"
  }

  truth_binding_arg=""
  if [ "$truth_present" -eq 1 ]; then
    chmod 0644 "$truth_tmp"
    [ -s "$truth_tmp" ] || {
      rm -f -- "$out_dir/feature-coverage.json.tmp" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
      die "staged feature-truth.json is empty"
    }
    validate_feature_truth_json "$truth_tmp" || {
      rm -f -- "$out_dir/feature-coverage.json.tmp" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
      die "staged feature-truth.json failed schema validation (the /api/features/truth payload plus 40/64-hex snapshot_head and 64-hex registry_sha256)"
    }
    truth_binding_arg="$truth_tmp"
  fi

  # Bind the artifacts to one commit and one registry digest before any of
  # them becomes a published final file or enters SHA256SUMS.
  validate_feature_artifacts_consistent \
    "$out_dir/registry.json" \
    "$out_dir/feature-coverage.json.tmp" \
    "$out_dir/feature-landings.json.tmp" \
    "$truth_binding_arg" || {
    rm -f -- "$out_dir/feature-coverage.json.tmp" "$out_dir/feature-landings.json.tmp" "$truth_tmp"
    die "feature artifacts cross-artifact consistency failed: registry.json, feature-coverage.json, feature-landings.json and feature-truth.json must share snapshot_head/head and registry_sha256, and the registry/coverage/cards/deliverables card sets and canonical deliverable lists must match"
  }

  mv -f -- "$out_dir/feature-coverage.json.tmp" "$out_dir/feature-coverage.json"
  artifacts+=(feature-coverage.json)
  say "staged feature-coverage.json"

  mv -f -- "$out_dir/feature-landings.json.tmp" "$out_dir/feature-landings.json"
  artifacts+=(feature-landings.json)
  say "staged feature-landings.json"

  if [ "$truth_present" -eq 1 ]; then
    mv -f -- "$truth_tmp" "$out_dir/feature-truth.json"
    artifacts+=(feature-truth.json)
    say "staged feature-truth.json"
  fi
fi

declare -A sums=()
if [ "$mode" = control-plane ]; then
  mapfile -t sorted_artifacts < <(printf '%s\n' "${artifacts[@]}" | LC_ALL=C sort)
  {
    for name in "${sorted_artifacts[@]}"; do
      sums[$name]=$(sha256_of "$out_dir/$name")
      printf '%s  %s\n' "${sums[$name]}" "$name"
    done
  } > "$sums_file.tmp"

  for name in "${sorted_artifacts[@]}"; do
    [ "$(sha256_of "$out_dir/$name")" = "${sums[$name]}" ] || {
      rm -f -- "$sums_file.tmp"
      die "$name changed while SHA256SUMS was written"
    }
  done
  mv -f -- "$sums_file.tmp" "$sums_file"

  for name in "${sorted_artifacts[@]}"; do say "sha256 ${sums[$name]}  $name"; done
  say "wrote $sums_file (mode=$mode artifacts=${#sorted_artifacts[@]})"
else
  {
    printf '# Spawn release manifest, read by scripts/fleet-sync-node.sh --manifest.\n'
    printf '# mode=%s\n' "$mode"
    printf 'spawn_sha=%s\n' "$spawn_sha"
    printf 'node_sha=%s\n' "$node_sha"
    printf 'artifacts=%s\n' "${artifacts_url:-$out_dir}"
    for name in "${artifacts[@]}"; do
      sums[$name]=$(sha256_of "$out_dir/$name")
      printf '%s  %s\n' "${sums[$name]}" "$name"
    done
  } > "$manifest.tmp"

  # Read the staged files back before publishing the manifest.
  for name in "${artifacts[@]}"; do
    [ "$(sha256_of "$out_dir/$name")" = "${sums[$name]}" ] || {
      rm -f -- "$manifest.tmp"
      die "$name changed while the manifest was written"
    }
  done
  mv -f -- "$manifest.tmp" "$manifest"

  for name in "${artifacts[@]}"; do say "sha256 ${sums[$name]}  $name"; done
  say "wrote $manifest (mode=$mode spawn=$spawn_sha node=$node_sha)"
fi
