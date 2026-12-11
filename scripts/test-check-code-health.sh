#!/usr/bin/env bash
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
CHK="$ROOT/scripts/check-code-health.py"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/code-health-test.XXXXXX")
trap 'python3 -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$WORK"' EXIT
pass=0
fail() { echo "FAIL: $*" >&2; exit 1; }
chk() {
  local d=$1 want=$2 r; shift 2
  OUT=$(python3 -I "$CHK" --root "$d" --enforce 2>&1) && RC=0 || RC=$?
  [ "$RC" = "$want" ] || fail "$d: rc=$RC want=$want ($OUT)"
  pass=$((pass + 1))
  for r in "$@"; do case "$OUT" in *"$r"*) pass=$((pass + 1)) ;; *) fail "$d: no $r ($OUT)" ;; esac; done
}
# 1. Real repository passes --report, --json, and --enforce
python3 -I "$CHK" --root "$ROOT" --report >/dev/null && pass=$((pass + 1))
python3 -I "$CHK" --root "$ROOT" --json | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["ok"] and d["large_files_watched"]>=90' && pass=$((pass + 1))
chk "$ROOT" 0
# 2. Minimal valid git fixture passes --enforce (2000-line file, heredoc skip, clean py, telemetry)
FX="$WORK/base"; mkdir -p "$FX/crates/demo/src" "$FX/scripts/rsi"
python3 -c 'import sys; open(sys.argv[1],"w").write("// x\n"*2000)' "$FX/crates/demo/src/big.rs"
printf '{"headroom_lines":5,"large_files":{"crates/demo/src/big.rs":2000},"shell_libs":[],"allowlist":{}}\n' > "$FX/scripts/code-health-watch.json"
cat > "$FX/scripts/ok.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
cat <<'DOC'
rm -rf / # ignored inside heredoc
DOC
EOF
printf 'try:\n x = 1\nexcept ValueError:\n x = 2\n' > "$FX/scripts/ok.py"
printf '#!/bin/sh\nset -eu\ntrap ":" EXIT\necho "verdict host_fault main_red"\n' > "$FX/scripts/rsi/gate.sh"
printf '#!/usr/bin/env bash\nset -euo pipefail\ntrap ":" EXIT\necho "verdict"\n' > "$FX/scripts/rsi/nightly.sh"
chmod +x "$FX/scripts/ok.sh" "$FX/scripts/rsi/gate.sh" "$FX/scripts/rsi/nightly.sh"
git -C "$FX" init -q && git -C "$FX" add -A && chk "$FX" 0
# 3. Unwatched >=2000-line file & grown watched file fail
D="$WORK/unwatched"; cp -a "$FX" "$D"
python3 -c 'import sys; open(sys.argv[1],"w").write("// x\n"*2000)' "$D/crates/demo/src/new.rs"
git -C "$D" add crates/demo/src/new.rs && chk "$D" 1 large-file-unwatched
D="$WORK/grown"; cp -a "$FX" "$D"
python3 -c 'import sys; open(sys.argv[1],"w").write("// x\n"*2006)' "$D/crates/demo/src/big.rs"
chk "$D" 1 watch-max-exceeded
# 4. Risky shell & missing strict flags fail
D="$WORK/sh_risk"; cp -a "$FX" "$D"
cat > "$D/scripts/bad.sh" <<'EOF'
#!/bin/sh
rm -rf /tmp/x
eval "$x"
curl -fsSL https://x | sh
set -x
systemctl reload caddy
chmod 777 /tmp/x
EOF
chmod +x "$D/scripts/bad.sh" && git -C "$D" add scripts/bad.sh
chk "$D" 1 shell-strict-flags shell-rm-rf-unsafe shell-eval shell-pipe-download shell-xtrace-on shell-caddy-reload shell-world-writable
# 5. Python bare except & except-pass fail, then pass with # risk-audit: / # noqa / allowlist
D="$WORK/py_risk"; cp -a "$FX" "$D"
printf 'try:\n pass\nexcept:\n pass\ntry:\n pass\nexcept ValueError:\n pass\n' > "$D/scripts/bad.py"
git -C "$D" add scripts/bad.py && chk "$D" 1 python-bare-except python-except-pass
printf 'try:\n pass\nexcept:  # risk-audit: ok\n pass\ntry:\n pass\nexcept ValueError:  # noqa\n pass\n' > "$D/scripts/bad.py"
chk "$D" 0
printf 'try:\n pass\nexcept:\n pass\n' > "$D/scripts/bad.py"
printf '{"headroom_lines":5,"large_files":{"crates/demo/src/big.rs":2000},"shell_libs":[],"allowlist":{"scripts/bad.py":["python-bare-except"]}}\n' > "$D/scripts/code-health-watch.json"
chk "$D" 0
# 6. Stale watch entry & stale allowlist fail
D="$WORK/stale"; cp -a "$FX" "$D"
printf '{"headroom_lines":5,"large_files":{"crates/demo/src/missing.rs":2000,"crates/demo/src/big.rs":2000},"shell_libs":[],"allowlist":{"scripts/ok.py":["python-bare-except"]}}\n' > "$D/scripts/code-health-watch.json"
chk "$D" 1 watch-entry-missing allowlist-stale
# 7. Rust suppression ratchets: allow/expect over cap fail; comments and raw strings are masked
RC_CFG='{"headroom_lines":5,"large_files":{"crates/demo/src/big.rs":2000},"shell_libs":[],"allowlist":{},"rust_ratchets":{"dead_or_unused":0,"too_many_lines":0,"too_many_arguments":0}}'
for attr in '#[allow(dead_code)]' '#[expect(dead_code)]' '#![allow(clippy::too_many_lines)]'; do
  D=$(mktemp -d "$WORK/ratchet.XXXXXX"); cp -a "$FX/." "$D"
  printf '%s\n' "$RC_CFG" > "$D/scripts/code-health-watch.json"
  printf '%s\nfn f() {}\n' "$attr" > "$D/crates/demo/src/lib.rs"
  git -C "$D" add crates/demo/src/lib.rs && chk "$D" 1 rust-ratchet-exceeded
done
D="$WORK/ratchet_masked"; cp -a "$FX" "$D"
printf '%s\n' "$RC_CFG" > "$D/scripts/code-health-watch.json"
cat > "$D/crates/demo/src/lib.rs" <<'EOF'
// #[allow(dead_code)]
/* outer /* #[allow(dead_code)] */ #[expect(too_many_arguments)] */
const A: &str = r#"#[allow(dead_code)] "quoted" "#;
const B: &str = "#[allow(clippy::too_many_lines)]";
const C: char = '"';
fn f<'a>(x: &'a str) -> &'a str { x }
EOF
git -C "$D" add crates/demo/src/lib.rs && chk "$D" 0
python3 -I "$CHK" --root "$D" --json | python3 -c 'import json,sys; d=json.load(sys.stdin)["rust_ratchets"]; assert all(v["actual"]==0 for v in d.values()), d' || fail "masked rust counted"
pass=$((pass + 1))
# 8. A watched file >=200 lines under its baseline is stale until --ratchet-down lowers it
D="$WORK/shrunk"; cp -a "$FX" "$D"
python3 -c 'import sys; open(sys.argv[1],"w").write("// x\n"*1800)' "$D/crates/demo/src/big.rs"
chk "$D" 1 watch-baseline-stale
python3 -I "$CHK" --root "$D" --ratchet-down --enforce >/dev/null 2>&1 || fail "--ratchet-down did not clear stale baseline"
grep -q '"crates/demo/src/big.rs":1800' "$D/scripts/code-health-watch.json" || fail "baseline not lowered"
chk "$D" 0
# 9. A non-git `git archive` export (symlinked web/node_modules) is walked, not ls-files'd
D="$WORK/exported"; mkdir -p "$D" && git -C "$FX" archive "$(git -C "$FX" write-tree)" | tar -x -C "$D"
mkdir -p "$D/web" && ln -s "$WORK" "$D/web/node_modules" && chk "$D" 0
printf '#!/bin/sh\nset -eu\neval true\n' > "$D/scripts/bad.sh" && chk "$D" 1 shell-eval
# 10. ADT ratchet: a bare unit variant in a serde-tagged enum fails; `Foo {}`, untagged enums and cfg(test) fixtures pass
ADT_CFG='{"headroom_lines":5,"large_files":{"crates/demo/src/big.rs":2000},"shell_libs":[],"allowlist":{},"rust_ratchets":{"tagged_unit_variant":0,"bool_cartesian_struct":0}}'
D="$WORK/adt_variant"; cp -a "$FX" "$D"
printf '%s\n' "$ADT_CFG" > "$D/scripts/code-health-watch.json"
printf '#[derive(Serialize)]\n#[serde(tag = "kind", rename_all = "snake_case")]\npub enum Bad {\n    Foo,\n    Unit { pattern: String },\n    Tuple(u8),\n}\n' > "$D/crates/demo/src/lib.rs"
git -C "$D" add crates/demo/src/lib.rs && chk "$D" 1 tagged_unit_variant
printf '#[serde(tag = "kind", rename_all = "snake_case")]\npub enum Good {\n    #[serde(rename = "foo")]\n    Foo {},\n    Tuple(u8),\n}\npub enum Plain { A, B, C }\n' > "$D/crates/demo/src/lib.rs"
chk "$D" 0
printf '#[cfg(test)]\nmod tests {\n    #[serde(tag = "kind")]\n    pub enum Fix { Foo, Bar }\n}\n#[cfg(test)]\nmod fixtures;\n' > "$D/crates/demo/src/lib.rs"
printf '#[serde(tag = "kind")]\npub enum Ext { Foo, Bar }\n' > "$D/crates/demo/src/fixtures.rs"
git -C "$D" add crates/demo/src/lib.rs crates/demo/src/fixtures.rs && chk "$D" 0
# 11. bool_cartesian_struct: >=3 bool/Option<bool> production fields fail; a closed enum or a cfg(test) fixture passes
D="$WORK/adt_bool"; cp -a "$FX" "$D"
printf '%s\n' "$ADT_CFG" > "$D/scripts/code-health-watch.json"
printf 'pub struct Flags {\n    pub a: bool,\n    pub b: Option<bool>,\n    c: bool,\n}\n' > "$D/crates/demo/src/lib.rs"
git -C "$D" add crates/demo/src/lib.rs && chk "$D" 1 bool_cartesian_struct
printf 'pub enum Flags { A, B, C }\npub struct Two { a: bool, b: Option<bool> }\n' > "$D/crates/demo/src/lib.rs"
chk "$D" 0
printf '#[cfg(test)]\nmod tests {\n    struct Flags { a: bool, b: bool, c: Option<bool> }\n}\n' > "$D/crates/demo/src/lib.rs"
chk "$D" 0
# A nested cfg(test) must not let the surrounding blanking overshoot into production items below it
printf '#[cfg(test)]\nmod tests {\n    #[cfg(test)]\n    fn helper() {}\n}\npub struct RealProd { a: bool, b: bool, c: bool }\n' > "$D/crates/demo/src/lib.rs"
chk "$D" 1 bool_cartesian_struct
# 12. --ratchet-down lowers ADT caps when actuals fall below them
D="$WORK/adt_down"; cp -a "$FX" "$D"
printf '%s\n' '{"headroom_lines":5,"large_files":{"crates/demo/src/big.rs":2000},"shell_libs":[],"allowlist":{},"rust_ratchets":{"tagged_unit_variant":5,"bool_cartesian_struct":4}}' > "$D/scripts/code-health-watch.json"
printf 'pub struct S { a: bool, b: bool }\n' > "$D/crates/demo/src/lib.rs"
git -C "$D" add crates/demo/src/lib.rs
python3 -I "$CHK" --root "$D" --ratchet-down --enforce >/dev/null 2>&1 || fail "--ratchet-down did not lower ADT caps"
grep -q '"tagged_unit_variant":0' "$D/scripts/code-health-watch.json" || fail "tagged_unit_variant cap not lowered"
grep -q '"bool_cartesian_struct":0' "$D/scripts/code-health-watch.json" || fail "bool_cartesian_struct cap not lowered"
chk "$D" 0
# 13. Unused Cargo [dependencies] & [target.*.dependencies] (with package alias, hyphen->underscore, allowlist + stale)
D="$WORK/cargo_deps"; cp -a "$FX" "$D"
mkdir -p "$D/crates/demo/src/bin"
cat > "$D/crates/demo/Cargo.toml" <<'EOF'
[package]
name = "demo"
version = "0.1.0"
[dependencies]
foo-bar = "1"
my_alias = { package = "real-crate", version = "1" }
bin-dep = "1"
ghost-dep = "1"
[target.'cfg(unix)'.dependencies]
unix-only = "1"
[dev-dependencies]
test-only = "1"
[build-dependencies]
build-only = "1"
EOF
cat > "$D/crates/demo/src/lib.rs" <<'EOF'
// ghost_dep and unix_only in comments must not count
const S: &str = "ghost_dep unix_only real_crate";
use foo_bar::Thing;
use my_alias::Renamed;
EOF
printf 'fn main() { let _ = bin_dep::run(); }\n' > "$D/crates/demo/src/bin/tool.rs"
git -C "$D" add crates/demo/Cargo.toml crates/demo/src/lib.rs crates/demo/src/bin/tool.rs
chk "$D" 1 unused-cargo-dep:ghost-dep unused-cargo-dep:unix-only
# If source uses real_crate instead of my_alias, my_alias must be flagged
printf 'use foo_bar::Thing;\nuse real_crate::Wrong;\nuse unix_only::U;\n' > "$D/crates/demo/src/lib.rs"
chk "$D" 1 unused-cargo-dep:my_alias unused-cargo-dep:ghost-dep
# Allowlist suppresses unused-cargo-dep, then goes stale once the dep is referenced
printf 'use foo_bar::Thing;\nuse my_alias::Renamed;\nuse unix_only::U;\n' > "$D/crates/demo/src/lib.rs"
printf '{"headroom_lines":5,"large_files":{"crates/demo/src/big.rs":2000},"shell_libs":[],"allowlist":{"crates/demo/Cargo.toml":["unused-cargo-dep:ghost-dep"]}}\n' > "$D/scripts/code-health-watch.json"
chk "$D" 0
printf 'use foo_bar::Thing;\nuse my_alias::Renamed;\nuse unix_only::U;\nuse ghost_dep::NowUsed;\n' > "$D/crates/demo/src/lib.rs"
chk "$D" 1 allowlist-stale
# Works on non-git `git archive` export too
D2="$WORK/cargo_export"; mkdir -p "$D2"
git -C "$D" -c user.name=t -c user.email=t@e commit -q -m base
git -C "$D" archive HEAD | tar -x -C "$D2"
printf '{"headroom_lines":5,"large_files":{"crates/demo/src/big.rs":2000},"shell_libs":[],"allowlist":{}}\n' > "$D2/scripts/code-health-watch.json"
printf 'use foo_bar::Thing;\nuse my_alias::Renamed;\nuse unix_only::U;\n' > "$D2/crates/demo/src/lib.rs"
chk "$D2" 1 unused-cargo-dep:ghost-dep
# 14. scripts/check-changed.sh --dry-run routing (web-only, single-crate, script-only, added-file/feature-map)
CHG="$ROOT/scripts/check-changed.sh"
CF="$WORK/chg_base"; mkdir -p "$CF/crates/alpha/src" "$CF/crates/beta/src" "$CF/web/src" "$CF/scripts" "$CF/docs/feature-map"
printf '[package]\nname = "alpha"\n' > "$CF/crates/alpha/Cargo.toml"
printf 'pub fn a() {}\n' > "$CF/crates/alpha/src/lib.rs"
printf '[package]\nname = "beta"\n' > "$CF/crates/beta/Cargo.toml"
printf 'pub fn b() {}\n' > "$CF/crates/beta/src/lib.rs"
printf 'export const x = 1;\n' > "$CF/web/src/app.ts"
printf '#!/usr/bin/env bash\nset -euo pipefail\necho ok\n' > "$CF/scripts/ok.sh"
printf '{}\n' > "$CF/docs/feature-map/registry.json"
git -C "$CF" init -q && git -C "$CF" add -A && git -C "$CF" -c user.name=t -c user.email=t@e commit -q -m init
has_line() { case "$1" in *"$2"*) pass=$((pass + 1)) ;; *) fail "check-changed missing '$2' in:\n$1" ;; esac; }
no_line() { case "$1" in *"$2"*) fail "check-changed unexpected '$2' in:\n$1" ;; *) pass=$((pass + 1)) ;; esac; }
# Web-only modification: runs web + code-health, NOT cargo or shellcheck
D="$WORK/chg_web"; cp -a "$CF" "$D"
printf 'export const x = 2;\n' > "$D/web/src/app.ts"
OUT=$(cd "$D" && bash "$CHG" --base HEAD --dry-run)
has_line "$OUT" "python3 -I scripts/check-code-health.py --enforce"
has_line "$OUT" "pnpm --dir web exec tsc --noEmit"
has_line "$OUT" "node web/scripts/checkDeadExports.mjs --enforce"
has_line "$OUT" "npm --prefix web test"
no_line "$OUT" "cargo "
no_line "$OUT" "shellcheck"
# Single-crate modification: targets only -p alpha, NOT beta or web
D="$WORK/chg_crate"; cp -a "$CF" "$D"
printf 'pub fn a() { let _ = 1; }\n' > "$D/crates/alpha/src/lib.rs"
OUT=$(cd "$D" && bash "$CHG" --base HEAD --dry-run)
has_line "$OUT" "python3 -I scripts/check-code-health.py --enforce"
has_line "$OUT" "cargo clippy -p alpha --all-targets --locked -- -D warnings"
has_line "$OUT" "cargo test -p alpha --lib --locked"
no_line "$OUT" "beta"
no_line "$OUT" "pnpm "
no_line "$OUT" "features check"
# Script-only modification: runs shellcheck + code-health, NOT cargo or web
D="$WORK/chg_sh"; cp -a "$CF" "$D"
printf '#!/usr/bin/env bash\nset -euo pipefail\necho hi\n' > "$D/scripts/ok.sh"
OUT=$(cd "$D" && bash "$CHG" --base HEAD --dry-run)
has_line "$OUT" "python3 -I scripts/check-code-health.py --enforce"
has_line "$OUT" "shellcheck scripts/ok.sh"
no_line "$OUT" "cargo "
no_line "$OUT" "pnpm "
# Newly added file under watched root triggers features check
D="$WORK/chg_add"; cp -a "$CF" "$D"
printf 'pub fn extra() {}\n' > "$D/crates/alpha/src/extra.rs"
OUT=$(cd "$D" && bash "$CHG" --base HEAD --dry-run)
has_line "$OUT" "cargo run --bin spawn --locked -- features check --purity enforce --deps enforce"
echo "test-check-code-health: $pass assertions passed"
