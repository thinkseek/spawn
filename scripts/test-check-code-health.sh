#!/usr/bin/env bash
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
# shellcheck source=deploy/test-common.sh
. "$ROOT/deploy/test-common.sh"
CHK="$ROOT/scripts/check-code-health.py"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/code-health-test.XXXXXX")
trap 'rm_tree "$WORK"' EXIT
die_fail() { echo "FAIL: $*" >&2; exit 1; }
chk() {
  local d=$1 want=$2 r; shift 2
  OUT=$(python3 -I "$CHK" --root "$d" --enforce 2>&1) && RC=0 || RC=$?
  [ "$RC" = "$want" ] || die_fail "$d: rc=$RC want=$want ($OUT)"
  passed=$((passed + 1))
  for r in "$@"; do case "$OUT" in *"$r"*) passed=$((passed + 1)) ;; *) die_fail "$d: no $r ($OUT)" ;; esac; done
}
clone_fx() { D="$WORK/$1"; cp -a "$FX" "$D"; }
FULL_RATCHETS='"rust_ratchets":{"dead_or_unused":0,"too_many_lines":0,"too_many_arguments":0,"tagged_unit_variant":0,"bool_cartesian_struct":0}'
write_watch() {
  local extra=${2:-}
  printf '{"headroom_lines":5,"large_files":{"crates/demo/src/big.rs":2000},%s,"shell_libs":[],"allowlist":{%s}%s}\n' \
    "$FULL_RATCHETS" "$1" "${extra:+,$extra}" > "$D/scripts/code-health-watch.json"
}
# 1. Real repository passes --report, --json, and --enforce
python3 -I "$CHK" --root "$ROOT" --report >/dev/null && passed=$((passed + 1))
python3 -I "$CHK" --root "$ROOT" --json |
  python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["ok"] and d["large_files_watched"]>=90' &&
  passed=$((passed + 1))
chk "$ROOT" 0
# 2. Minimal valid git fixture passes --enforce (2000-line file, heredoc skip, clean py, telemetry)
FX="$WORK/base"; mkdir -p "$FX/crates/demo/src" "$FX/scripts/rsi"
python3 -c 'import sys; open(sys.argv[1],"w").write("// x\n"*2000)' "$FX/crates/demo/src/big.rs"
D="$FX"; write_watch ""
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
clone_fx unwatched
python3 -c 'import sys; open(sys.argv[1],"w").write("// x\n"*2000)' "$D/crates/demo/src/new.rs"
git -C "$D" add crates/demo/src/new.rs && chk "$D" 1 large-file-unwatched
clone_fx grown
python3 -c 'import sys; open(sys.argv[1],"w").write("// x\n"*2006)' "$D/crates/demo/src/big.rs"
chk "$D" 1 watch-max-exceeded
# 4. Risky shell & missing strict flags fail
clone_fx sh_risk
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
# 4b. Quote-aware comments, broadened rm -R / --recursive --force, and .bash scanning
clone_fx sh_quote
cat > "$D/scripts/quote.sh" <<'EOF'
#!/bin/sh
set -eu
printf '%s\n' 'safe # text' "safe # text"
eval "$x"
EOF
chmod +x "$D/scripts/quote.sh" && git -C "$D" add scripts/quote.sh && chk "$D" 1 shell-eval
clone_fx sh_rm_broad
cat > "$D/scripts/rm.sh" <<'EOF'
#!/bin/sh
set -eu
rm -Rf /tmp/x
rm -R -f /tmp/y
rm --recursive --force /tmp/z
EOF
chmod +x "$D/scripts/rm.sh" && git -C "$D" add scripts/rm.sh && chk "$D" 1 shell-rm-rf-unsafe
clone_fx sh_bash
printf '#!/bin/sh\nset -eu\nrm -rf /tmp/x\n' >"$D/scripts/bad.bash"
chmod +x "$D/scripts/bad.bash" && git -C "$D" add scripts/bad.bash && chk "$D" 1 shell-rm-rf-unsafe
# 4c. Heredoc bodies fed to shell interpreters are scanned; data heredocs stay ignored
clone_fx sh_heredoc
cat > "$D/scripts/heredoc-bad.sh" <<'EOF'
#!/bin/sh
set -eu
sh -s <<'BODY'
rm -rf /tmp/x
BODY
cat <<'DATA'
rm -rf /tmp/ignored
DATA
EOF
chmod +x "$D/scripts/heredoc-bad.sh" && git -C "$D" add scripts/heredoc-bad.sh
chk "$D" 1 shell-rm-rf-unsafe
clone_fx sh_heredoc_pipe
cat > "$D/scripts/heredoc-pipe.sh" <<'EOF'
#!/bin/sh
set -eu
cat <<'BODY' | bash
eval "$x"
BODY
python3 -I - <<'PY'
eval "$x"
PY
EOF
chmod +x "$D/scripts/heredoc-pipe.sh" && git -C "$D" add scripts/heredoc-pipe.sh
chk "$D" 1 shell-eval
# 4d. Quoted << never opens a phantom heredoc; heredoc bodies never satisfy outer strict flags/traps
clone_fx sh_phantom_heredoc
cat > "$D/scripts/phantom.sh" <<'EOF'
#!/bin/sh
set -eu
echo "see <<EOF docs"
eval "$x"
echo 'see <<DOC docs'
rm -rf /tmp/x
EOF
chmod +x "$D/scripts/phantom.sh" && git -C "$D" add scripts/phantom.sh
chk "$D" 1 shell-eval shell-rm-rf-unsafe
clone_fx sh_body_strict_data
cat > "$D/scripts/body-strict.sh" <<'EOF'
#!/bin/sh
cat <<'DOC'
set -euo pipefail
DOC
EOF
chmod +x "$D/scripts/body-strict.sh" && git -C "$D" add scripts/body-strict.sh
chk "$D" 1 shell-strict-flags
clone_fx sh_body_strict_exec
cat > "$D/scripts/body-strict.sh" <<'EOF'
#!/bin/sh
sh -s <<'BODY'
set -euo pipefail
BODY
EOF
chmod +x "$D/scripts/body-strict.sh" && git -C "$D" add scripts/body-strict.sh
chk "$D" 1 shell-strict-flags
clone_fx sh_rsi_body_trap
cat > "$D/scripts/rsi/gate.sh" <<'EOF'
#!/bin/sh
set -eu
sh -s <<'BODY'
trap ":" EXIT
echo "verdict host_fault main_red"
BODY
EOF
chmod +x "$D/scripts/rsi/gate.sh" && git -C "$D" add scripts/rsi/gate.sh
chk "$D" 1 rsi-trap-missing gate-telemetry-missing
# 4e. Shell-interpreter heredoc detection handles quoting/escapes, redirection-first,
# sudo options, env -S, source/dot /dev/stdin, and line continuations
hd_case() {
  clone_fx "hd_$1"
  cat > "$D/scripts/hd-case.sh"
  chmod +x "$D/scripts/hd-case.sh" && git -C "$D" add scripts/hd-case.sh && chk "$D" 1 shell-eval
}
hd_case quoted_bash <<'EOF'
#!/bin/sh
set -eu
"bash" <<'BODY'
eval "$x"
BODY
EOF
hd_case escaped_bash <<'EOF'
#!/bin/sh
set -eu
\bash <<'BODY'
eval "$x"
BODY
EOF
hd_case redir_before <<'EOF'
#!/bin/sh
set -eu
<<'BODY' bash
eval "$x"
BODY
EOF
hd_case pipe_sudo_options <<'EOF'
#!/bin/sh
set -eu
cat <<'BODY' | sudo -E bash
eval "$x"
BODY
EOF
hd_case env_split <<'EOF'
#!/bin/sh
set -eu
env -S 'bash -e' <<'BODY'
eval "$x"
BODY
EOF
hd_case source_devstdin <<'EOF'
#!/bin/sh
set -eu
source /dev/stdin <<'BODY'
eval "$x"
BODY
EOF
hd_case dot_devstdin <<'EOF'
#!/bin/sh
set -eu
. /dev/stdin <<'BODY'
eval "$x"
BODY
EOF
hd_case continuation <<'EOF'
#!/bin/sh
set -eu
bash \
  <<'BODY'
eval "$x"
BODY
EOF
hd_case reserved_if_then <<'EOF'
#!/bin/sh
set -eu
if true; then bash <<'BODY'
eval "$x"
BODY
EOF
hd_case timeout_wrapper <<'EOF'
#!/bin/sh
set -eu
timeout 5 bash <<'BODY'
eval "$x"
BODY
EOF
hd_case nice_wrapper <<'EOF'
#!/bin/sh
set -eu
nice -n 5 bash <<'BODY'
eval "$x"
BODY
EOF
hd_case sudo_long_user <<'EOF'
#!/bin/sh
set -eu
sudo --user root bash <<'BODY'
eval "$x"
BODY
EOF
hd_case pipe_segment_offset <<'EOF'
#!/bin/sh
set -eu
foo | bar | bash <<'BODY' | cat
eval "$x"
BODY
EOF
hd_case ansi_c_delim <<'EOF'
#!/bin/sh
set -eu
bash <<$'BO\x44Y'
eval "$x"
BODY
EOF
hd_case locale_delim <<'EOF'
#!/bin/sh
set -eu
bash <<$"BODY"
eval "$x"
BODY
EOF
hd_case backtick_cmdsubst <<'EOF'
#!/bin/sh
set -eu
x=`bash <<'BODY'`
eval "$x"
BODY
EOF
hd_case unterminated_heredoc <<'EOF'
#!/bin/sh
set -eu
cat <<'NEVER'
eval "$x"
EOF
hd_case comment_continuation <<'EOF'
#!/bin/sh
set -eu
true # trailing comment \
bash <<'BODY'
eval "$x"
BODY
EOF
hd_case source_procsub <<'EOF'
#!/bin/sh
set -eu
source <(cat <<'BODY'
eval "$x"
BODY
)
EOF
hd_case dot_procsub <<'EOF'
#!/bin/sh
set -eu
. <(cat <<'BODY'
eval "$x"
BODY
)
EOF
hd_case dot_devfd <<'EOF'
#!/bin/sh
set -eu
. /dev/fd/3 <<'BODY'
eval "$x"
BODY
EOF
# 5. Python bare except & except-pass fail, then pass with # risk-audit: / # noqa / allowlist
clone_fx py_risk
printf 'try:\n pass\nexcept:\n pass\ntry:\n pass\nexcept ValueError:\n pass\n' > "$D/scripts/bad.py"
git -C "$D" add scripts/bad.py && chk "$D" 1 python-bare-except python-except-pass
printf 'try:\n pass\nexcept:  # risk-audit: ok\n pass\ntry:\n pass\nexcept ValueError:  # noqa\n pass\n' > "$D/scripts/bad.py"
chk "$D" 0
printf 'try:\n pass\nexcept:\n pass\n' > "$D/scripts/bad.py"
write_watch '"scripts/bad.py":["python-bare-except"]'
chk "$D" 0
# 6. Stale watch entry & stale allowlist fail
clone_fx stale
cat > "$D/scripts/code-health-watch.json" <<'EOF'
{"headroom_lines":5,"large_files":{"crates/demo/src/missing.rs":2000,"crates/demo/src/big.rs":2000},"rust_ratchets":{"dead_or_unused":0,"too_many_lines":0,"too_many_arguments":0,"tagged_unit_variant":0,"bool_cartesian_struct":0},"shell_libs":[],"allowlist":{"scripts/ok.py":["python-bare-except"]}}
EOF
chk "$D" 1 watch-entry-missing allowlist-stale
# 7. Rust suppression ratchets: allow/expect over cap fail; comments and raw strings are masked
RC_EXTRA='"rust_ratchets":{"dead_or_unused":0,"too_many_lines":0,"too_many_arguments":0,"tagged_unit_variant":0,"bool_cartesian_struct":0}'
for attr in '#[allow(dead_code)]' '#[expect(dead_code)]' '#![allow(clippy::too_many_lines)]' '#[cfg_attr(not(test), allow(dead_code))]' '#[cfg_attr(feature = "x", expect(clippy::too_many_lines))]'; do
  D=$(mktemp -d "$WORK/ratchet.XXXXXX"); cp -a "$FX/." "$D"
  write_watch "" "$RC_EXTRA"
  printf '%s\nfn f() {}\n' "$attr" > "$D/crates/demo/src/lib.rs"
  git -C "$D" add crates/demo/src/lib.rs && chk "$D" 1 rust-ratchet-exceeded
done
clone_fx ratchet_masked
write_watch "" "$RC_EXTRA"
cat > "$D/crates/demo/src/lib.rs" <<'EOF'
// #[allow(dead_code)]
/* outer /* #[allow(dead_code)] */ #[expect(too_many_arguments)] */
const A: &str = r#"#[allow(dead_code)] "quoted" "#;
const B: &str = "#[allow(clippy::too_many_lines)]";
const C: char = '"';
fn f<'a>(x: &'a str) -> &'a str { x }
EOF
git -C "$D" add crates/demo/src/lib.rs && chk "$D" 0
python3 -I "$CHK" --root "$D" --json |
  python3 -c 'import json,sys; d=json.load(sys.stdin)["rust_ratchets"]; assert all(v["actual"]==0 for v in d.values()), d' ||
  die_fail "masked rust counted"
passed=$((passed + 1))
# 7b. rust_ratchets schema is fail-closed: missing and unknown keys both reject
clone_fx ratchet_missing
write_watch "" '"rust_ratchets":{"dead_or_unused":0,"too_many_lines":0,"too_many_arguments":0,"tagged_unit_variant":0}'
chk "$D" 2 "invalid rust_ratchets"
clone_fx ratchet_unknown
write_watch "" '"rust_ratchets":{"dead_or_unused":0,"too_many_lines":0,"too_many_arguments":0,"tagged_unit_variant":0,"bool_cartesian_struct":0,"bogus_metric":0}'
chk "$D" 2 "invalid rust_ratchets"
# 8. A watched file >=200 lines under its baseline is stale until --ratchet-down lowers it
clone_fx shrunk
python3 -c 'import sys; open(sys.argv[1],"w").write("// x\n"*1800)' "$D/crates/demo/src/big.rs"
chk "$D" 1 watch-baseline-stale
python3 -I "$CHK" --root "$D" --ratchet-down --enforce >/dev/null 2>&1 ||
  die_fail "--ratchet-down did not clear stale baseline"
grep -q '"crates/demo/src/big.rs":1800' "$D/scripts/code-health-watch.json" ||
  die_fail "baseline not lowered"
chk "$D" 0
# 9. A non-git `git archive` export (symlinked web/node_modules) is walked, not ls-files'd
D="$WORK/exported"; mkdir -p "$D" && git -C "$FX" archive "$(git -C "$FX" write-tree)" | tar -x -C "$D"
mkdir -p "$D/web" && ln -s "$WORK" "$D/web/node_modules" && chk "$D" 0
printf '#!/bin/sh\nset -eu\neval true\n' > "$D/scripts/bad.sh" && chk "$D" 1 shell-eval
# 10. ADT ratchet: a bare unit variant in a serde-tagged enum fails; `Foo {}`, untagged enums and cfg(test) fixtures pass
ADT_EXTRA='"rust_ratchets":{"dead_or_unused":0,"too_many_lines":0,"too_many_arguments":0,"tagged_unit_variant":0,"bool_cartesian_struct":0}'
clone_fx adt_variant
write_watch "" "$ADT_EXTRA"
cat > "$D/crates/demo/src/lib.rs" <<'EOF'
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Bad {
    Foo,
    Unit { pattern: String },
    Tuple(u8),
}
EOF
git -C "$D" add crates/demo/src/lib.rs && chk "$D" 1 tagged_unit_variant
cat > "$D/crates/demo/src/lib.rs" <<'EOF'
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Good {
    #[serde(rename = "foo")]
    Foo {},
    Tuple(u8),
}
pub enum Plain { A, B, C }
EOF
chk "$D" 0
printf '#[cfg(test)]\nmod tests {\n    #[serde(tag = "kind")]\n    pub enum Fix { Foo, Bar }\n}\n#[cfg(test)]\nmod fixtures;\n' > "$D/crates/demo/src/lib.rs"
printf '#[serde(tag = "kind")]\npub enum Ext { Foo, Bar }\n' > "$D/crates/demo/src/fixtures.rs"
git -C "$D" add crates/demo/src/lib.rs crates/demo/src/fixtures.rs && chk "$D" 0
# 11. bool_cartesian_struct: >=3 bool/Option<bool> production fields fail; a closed enum or a cfg(test) fixture passes
clone_fx adt_bool
write_watch "" "$ADT_EXTRA"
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
clone_fx adt_down
write_watch "" '"rust_ratchets":{"dead_or_unused":0,"too_many_lines":0,"too_many_arguments":0,"tagged_unit_variant":5,"bool_cartesian_struct":4}'
printf 'pub struct S { a: bool, b: bool }\n' > "$D/crates/demo/src/lib.rs"
git -C "$D" add crates/demo/src/lib.rs
python3 -I "$CHK" --root "$D" --ratchet-down --enforce >/dev/null 2>&1 ||
  die_fail "--ratchet-down did not lower ADT caps"
grep -q '"tagged_unit_variant":0' "$D/scripts/code-health-watch.json" ||
  die_fail "tagged_unit_variant cap not lowered"
grep -q '"bool_cartesian_struct":0' "$D/scripts/code-health-watch.json" ||
  die_fail "bool_cartesian_struct cap not lowered"
chk "$D" 0
# 13. Unused Cargo [dependencies] & [target.*.dependencies] (with package alias, hyphen->underscore, allowlist + stale)
clone_fx cargo_deps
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
write_watch '"crates/demo/Cargo.toml":["unused-cargo-dep:ghost-dep"]'
chk "$D" 0
printf 'use foo_bar::Thing;\nuse my_alias::Renamed;\nuse unix_only::U;\nuse ghost_dep::NowUsed;\n' > "$D/crates/demo/src/lib.rs"
chk "$D" 1 allowlist-stale
# Works on non-git `git archive` export too
D2="$WORK/cargo_export"; mkdir -p "$D2"
git -C "$D" -c user.name=t -c user.email=t@e commit -q -m base
git -C "$D" archive HEAD | tar -x -C "$D2"
D="$D2"; write_watch ""
printf 'use foo_bar::Thing;\nuse my_alias::Renamed;\nuse unix_only::U;\n' > "$D2/crates/demo/src/lib.rs"
chk "$D2" 1 unused-cargo-dep:ghost-dep
# 14. scripts/check-changed.sh --dry-run routing (web-only, single-crate, script-only, added-file/feature-map)
CHG="$ROOT/scripts/check-changed.sh"
CF="$WORK/chg_base"; mkdir -p "$CF/crates/alpha/src" "$CF/crates/beta/src" "$CF/web/src" "$CF/scripts" "$CF/deploy" "$CF/docs/feature-map"
printf '[package]\nname = "alpha"\n' > "$CF/crates/alpha/Cargo.toml"
printf 'pub fn a() {}\n' > "$CF/crates/alpha/src/lib.rs"
printf '[package]\nname = "beta"\n' > "$CF/crates/beta/Cargo.toml"
printf 'pub fn b() {}\n' > "$CF/crates/beta/src/lib.rs"
printf 'export const x = 1;\n' > "$CF/web/src/app.ts"
printf '#!/usr/bin/env bash\nset -euo pipefail\necho ok\n' > "$CF/scripts/ok.sh"
printf '#!/usr/bin/env bash\nset -euo pipefail\necho ok\n' > "$CF/deploy/ok.sh"
printf '{}\n' > "$CF/docs/feature-map/registry.json"
git -C "$CF" init -q && git -C "$CF" add -A && git -C "$CF" -c user.name=t -c user.email=t@e commit -q -m init
has_line() { case "$1" in *"$2"*) passed=$((passed + 1)) ;; *) die_fail "check-changed missing '$2' in:\n$1" ;; esac; }
no_line() { case "$1" in *"$2"*) die_fail "check-changed unexpected '$2' in:\n$1" ;; *) passed=$((passed + 1)) ;; esac; }
run_chg() {
  D="$WORK/$1"; cp -a "$CF" "$D"; printf '%s\n' "$3" > "$D/$2"
  OUT=$(cd "$D" && bash "$CHG" --base HEAD --dry-run)
}
run_chg chg_web web/src/app.ts 'export const x = 2;'
for s in "python3 -I scripts/check-code-health.py --enforce" "pnpm --dir web exec tsc --noEmit" \
  "node web/scripts/checkDeadExports.mjs --enforce" "npm --prefix web test"; do has_line "$OUT" "$s"; done
for s in "cargo " "shellcheck"; do no_line "$OUT" "$s"; done
run_chg chg_crate crates/alpha/src/lib.rs 'pub fn a() { let _ = 1; }'
for s in "python3 -I scripts/check-code-health.py --enforce" \
  "cargo clippy -p alpha --all-targets --locked -- -D warnings" \
  "cargo test -p alpha --lib --locked"; do has_line "$OUT" "$s"; done
for s in "beta" "pnpm " "features check"; do no_line "$OUT" "$s"; done
run_chg chg_sh scripts/ok.sh $'#!/usr/bin/env bash\nset -euo pipefail\necho hi'
for s in "python3 -I scripts/check-code-health.py --enforce" "shellcheck scripts/ok.sh"; do has_line "$OUT" "$s"; done
for s in "cargo " "pnpm "; do no_line "$OUT" "$s"; done
run_chg chg_deploy deploy/ok.sh $'#!/usr/bin/env bash\nset -euo pipefail\necho hi'
for s in "python3 -I scripts/check-code-health.py --enforce" "shellcheck deploy/ok.sh"; do has_line "$OUT" "$s"; done
run_chg chg_add crates/alpha/src/extra.rs 'pub fn extra() {}'
has_line "$OUT" "cargo run --bin spawn --locked -- features check --purity enforce --deps enforce"
run_chg chg_unicode 'crates/alpha/src/héllo.rs' 'pub fn hello() {}'
for s in "python3 -I scripts/check-code-health.py --enforce" \
  "cargo clippy -p alpha --all-targets --locked -- -D warnings" \
  "cargo test -p alpha --lib --locked"; do has_line "$OUT" "$s"; done
run_chg_doc() {
  D="$WORK/$1"; cp -a "$CF" "$D"; mkdir -p "$(dirname "$D/$2")"; printf '%s\n' "$3" > "$D/$2"
  OUT=$(cd "$D" && bash "$CHG" --base HEAD --dry-run)
}
run_chg_doc chg_deploy_md deploy/systemd/README.md '# systemd'
has_line "$OUT" "python3 -I scripts/check-docs.py"
run_chg_doc chg_web_sha web/affectui.sha256 '0000  x'
has_line "$OUT" "python3 -I scripts/check-docs.py"
run_chg_doc chg_ipc_manifest crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256 '0000  x'
has_line "$OUT" "python3 -I scripts/check-docs.py"
# 15. Coupling complexity & Compress-History trigger (--coupling / --coupling-window)
python3 -I "$CHK" --root "$ROOT" --coupling --json |
  python3 -c 'import json,sys; d=json.load(sys.stdin); c=d["coupling"]; assert d["ok"] and c["analyzed_commits"]>=1 and isinstance(c["compress_candidates"], list) and c["top_modules"]' &&
  passed=$((passed + 1))
if python3 -I "$CHK" --root "$ROOT" --coupling --coupling-window 0 >/dev/null 2>&1; then
  die_fail "window=0 must exit 2"
else
  [ "$?" = 2 ] && passed=$((passed + 1)) || die_fail "window=0 wrong rc"
fi
CP="$WORK/coupling_fx"; mkdir -p "$CP/crates/alpha/src" "$CP/crates/beta/src" "$CP/scripts"
cat > "$CP/crates/alpha/Cargo.toml" <<'EOF'
[package]
name = "alpha"
EOF
cat > "$CP/crates/beta/Cargo.toml" <<'EOF'
[package]
name = "beta"
[dependencies]
alpha = { path = "../alpha" }
EOF
printf 'pub mod core;\npub mod hub;\n' > "$CP/crates/alpha/src/lib.rs"
printf 'pub fn c() {}\n' > "$CP/crates/alpha/src/core.rs"
printf 'use crate::core::c;\npub fn h() { c(); }\n#[cfg(test)]\nmod tests { use crate::unused_test_edge::x; }\n' > "$CP/crates/alpha/src/hub.rs"
printf 'use alpha::hub::h;\npub fn b() { h(); }\n' > "$CP/crates/beta/src/lib.rs"
printf 'pub fn t() {}\n' > "$CP/crates/beta/src/lib_tests.rs"
printf '{"headroom_lines":100,"large_files":{"crates/alpha/src/hub.rs":4},%s,"shell_libs":[],"allowlist":{}}\n' "$FULL_RATCHETS" > "$CP/scripts/code-health-watch.json"
git -C "$CP" init -q && git -C "$CP" add -A && git -C "$CP" -c user.name=t -c user.email=t@e commit -q -m "c0"
for i in 1 2 3 4; do
  printf '// touch %s\n' "$i" >> "$CP/crates/alpha/src/hub.rs"
  printf '// touch %s\n' "$i" >> "$CP/crates/beta/src/lib.rs"
  printf '// test %s\n' "$i" >> "$CP/crates/beta/src/lib_tests.rs"
  git -C "$CP" add -A && git -C "$CP" -c user.name=t -c user.email=t@e commit -q -m "c$i"
done
python3 -I "$CHK" --root "$CP" --coupling --coupling-window 10 --json |
  python3 -c '
import json, sys
d = json.load(sys.stdin)
c = d["coupling"]
assert d["ok"], d
assert c["analyzed_commits"] == 5 and c["cross_crate_commits"] >= 4, c
mods = {m["module"]: m for m in c["top_modules"]}
hub = mods["alpha::hub"]
assert hub["fan_in"] == 1 and hub["fan_out"] == 1 and hub["static_coupling"] == 1, hub
assert hub["touches"] == 5 and hub["cross_crate_touches"] >= 4 and hub["test_cochange_ratio"] >= 0.8, hub
assert "headroom_critical" in hub["reasons"], hub
assert c["compress_history_due"] is True, c
assert any(p["a"] == "alpha::hub" and p["b"] == "beta::lib" and p["commits"] >= 4 for p in c["top_cochange_pairs"]), c
' && passed=$((passed + 1))
# Non-git archive export degrades cleanly with analyzed_commits == 0
CP_EXP="$WORK/coupling_export"; mkdir -p "$CP_EXP"
git -C "$CP" archive HEAD | tar -x -C "$CP_EXP"
python3 -I "$CHK" --root "$CP_EXP" --coupling --json |
  python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["ok"] and d["coupling"]["analyzed_commits"] == 0 and d["coupling"]["top_modules"]' &&
  passed=$((passed + 1))
echo "test-check-code-health: $passed assertions passed"
