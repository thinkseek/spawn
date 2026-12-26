//! Content-addressed input closure digests (`spawn-feature-input-closure-v3`)
//! for every runnable feature verification check.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::{fs, path::Path};

use spawn_core::coord::{Sha256, baseline_check_digest};
use spawn_core::feature_coverage::{CompiledBoundary, FeatureNode, FeatureRegistry, RelationKind};
use spawn_core::feature_deps::{CodeGraph, Scope, Unit, UnitKind, is_test_only_path};

use crate::feature_landings::sha256_file_hex;

type Adj<'a> = BTreeMap<&'a str, Vec<(&'a str, Option<&'a str>)>>;
type FileSet = BTreeSet<String>;

const MAGIC: &str = "spawn-feature-input-closure-v3";
const SKIP: &str = ".git node_modules dist target";
const CARGO_ROOT: &str = "Cargo.toml Cargo.lock rust-toolchain.toml";
const DOCS_CODE: &str = "scripts/check-docs.py docs/feature-map/registry.json web/src/navigation.ts web/src/App.tsx crates/spawn-cli/src/serve.rs crates/spawn-node-proto/src/terminal_bridge.rs";
const DOCS_DIRS: &str = "deploy/ web/src/components/ui/ crates/spawn-core/testdata/spawn-ipc-v1/";
const SH_LEAVES: &str = "scripts/ deploy/ rsi/scenarios/lib/ rsi/scenarios/protected rsi/scenarios/web-dependencies-reviewed";
const REF_PREFS: &str =
    "web/src/ web/test/ scripts/ deploy/ crates/ rsi/scenarios/ docs/feature-map/registry.json";
const CLI_TEST_INC: &str =
    "docs/api.md docs/SPAWN-MANUAL.tree.md crates/spawn-core/testdata/spawn-ipc-v1/routes.json";
const PG_EXTRA: &str = "crates/spawn-postgres/tests/first-shapes.sql crates/spawn-core/testdata/context-v1/task-contract.ctx crates/spawn-core/testdata/context-v1/handoff-packet.ctx";
const WEB_EXTRA: &str = "docs/ web/src/ crates/spawn-node-proto/testdata/spawn-e2e-v2/ crates/spawn-node-proto/testdata/pkcs8-ed25519-v2/";
const HC_DIRS: &str = "crates/spawn-hc/ crates/ghostty-vt/";
const TRUTH_DIRS: &str = "crates/ web/ scripts/ deploy/ rsi/scenarios/";
const HEALTH_PREFS: &str = "crates/ scripts/ deploy/ web/src/";
const SPAWN_MARKS: &str = "SPAWN_BIN bb_init_ bb_scenario_bootstrap bb_serve blackbox-common.sh journey-common.sh backup-common.sh";

fn ext(p: &str, e: &str) -> bool {
    Path::new(p)
        .extension()
        .is_some_and(|x| x.eq_ignore_ascii_case(e))
}

fn is_fixture(p: &str) -> bool {
    p.contains("/testdata/") || p.contains("/fixtures/")
}

fn is_prose(p: &str) -> bool {
    ext(p, "md") && !is_fixture(p)
}

fn is_prod_src(p: &str) -> bool {
    !is_prose(p) && !is_test_only_path(p)
}

fn walk(root: &Path, dir: &str, bound: &CompiledBoundary<'_>, out: &mut FileSet) {
    let Ok(entries) = fs::read_dir(root.join(dir)) else {
        return;
    };
    for e in entries.flatten() {
        let (Ok(ft), Some(n)) = (e.file_type(), e.file_name().to_str().map(str::to_owned)) else {
            continue;
        };
        let sep = if dir.is_empty() { "" } else { "/" };
        let rel = format!("{dir}{sep}{n}");
        if ft.is_dir()
            && !SKIP.split(' ').any(|s| s == n)
            && bound.match_directory_exclusion(&rel).is_none()
        {
            walk(root, &rel, bound, out);
        } else if ft.is_file()
            && bound
                .match_exclusion(&rel)
                .is_none_or(|r| is_fixture(&rel) && r.category != "secrets")
        {
            out.insert(rel);
        }
    }
}

fn put_w(all: &FileSet, words: &str, out: &mut FileSet) {
    out.extend(
        words
            .split(' ')
            .filter(|w| all.contains(*w))
            .map(Into::into),
    );
}

fn add_p(all: &FileSet, prefs: &str, keep: impl Fn(&str) -> bool, out: &mut FileSet) {
    for p in prefs.split(' ') {
        out.extend(all.iter().filter(|x| x.starts_with(p) && keep(x)).cloned());
    }
}

fn push_manifests(all: &FileSet, u: &Unit, cli_tests: bool, out: &mut FileSet) {
    let names = match u.kind {
        UnitKind::CargoPackage => "Cargo.toml build.rs",
        UnitKind::NpmPackage => "package.json pnpm-lock.yaml tsconfig.json vite.config.ts",
        UnitKind::PythonPackage => "pyproject.toml",
        UnitKind::GoModule => "go.mod go.sum",
    };
    let (dir, ok) = (u.root.trim_end_matches('/'), |p: &str| !is_prose(p));
    let sep = if dir.is_empty() { "" } else { "/" };
    for n in names.split(' ') {
        put_w(all, &format!("{dir}{sep}{n}"), out);
    }
    if u.kind == UnitKind::CargoPackage {
        put_w(all, CARGO_ROOT, out);
    }
    let cas_tree = "crates/spawn-node-proto/testdata/node-protocol-v1/tree/";
    if dir == "crates/spawn-postgres" {
        add_p(all, "crates/spawn-postgres/sql/", ok, out);
        put_w(all, PG_EXTRA, out);
    } else if dir == "crates/spawn-cas" {
        add_p(all, cas_tree, ok, out);
    } else if dir == "crates/spawn-cli" && cli_tests {
        put_w(all, CLI_TEST_INC, out);
    }
}

fn seed_owned(node: &FeatureNode, out: &mut FileSet) {
    let any = node.files.iter().any(|p| !is_prose(p));
    out.extend(node.files.iter().filter(|p| !any || !is_prose(p)).cloned());
}

struct Ctx<'a> {
    root: &'a Path,
    all: FileSet,
    by_id: BTreeMap<&'a str, &'a FeatureNode>,
    g: &'a CodeGraph,
    units: BTreeMap<&'a str, &'a Unit>,
    prod: Adj<'a>,
    extra: Adj<'a>,
}

fn seed_cargo(ctx: &Ctx<'_>, seg: &str, closure: &mut FileSet, test_seeds: &mut FileSet) {
    let (mut mask, mut pkg, mut tests, mut narrow) = (0u8, None, Vec::new(), false);
    let mut it = seg.split_whitespace();
    while let Some(t) = it.next() {
        match t {
            "cargo" => mask |= 1,
            "test" => mask |= 2,
            "-p" | "--package" => pkg = it.next(),
            "--test" => {
                narrow = true;
                tests.extend(it.next());
            }
            "--lib" | "--bin" | "--bins" | "--doc" => narrow = true,
            _ => {}
        }
    }
    let (3, Some(pkg)) = (mask, pkg) else { return };
    let (all, ok) = (&ctx.all, |p: &str| !is_prose(p));
    if let Ok(toml) = fs::read_to_string(ctx.root.join(format!("crates/{pkg}/Cargo.toml"))) {
        for u in ctx.units.values() {
            let dir = u.root.trim_end_matches('/');
            if u.kind == UnitKind::CargoPackage
                && dir.rsplit('/').next().is_some_and(|n| toml.contains(n))
            {
                add_p(all, &format!("{dir}/src/"), is_prod_src, closure);
            }
        }
    }
    if tests.is_empty() {
        let pref = format!("crates/{pkg}/{}", if narrow { "src/" } else { "" });
        add_p(all, &pref, ok, test_seeds);
        add_p(all, &pref, ok, closure);
        return;
    }
    for n in tests {
        put_w(all, &format!("crates/{pkg}/tests/{n}.rs"), closure);
    }
    add_p(all, &format!("crates/{pkg}/tests/common/"), ok, closure);
    add_p(all, &format!("crates/{pkg}/src/"), is_prod_src, closure);
}

fn seed_check(
    ctx: &Ctx<'_>,
    node: &FeatureNode,
    k: &str,
    c: &str,
    closure: &mut FileSet,
    ts: &mut FileSet,
) -> (FileSet, bool) {
    let (mut entry, mut leaf) = (FileSet::new(), FileSet::new());
    match k {
        "scenario" => put_w(&ctx.all, &format!("rsi/scenarios/{c}.sh"), &mut entry),
        "check" => put_w(&ctx.all, &format!("rsi/scenarios/check-{c}.sh"), &mut entry),
        "test" => {
            for seg in c.split("&&").flat_map(|s| s.split(';')) {
                seed_cargo(ctx, seg, &mut entry, ts);
                for t in seg.split_whitespace() {
                    let w = t.trim_matches(|ch| "\"',();".contains(ch));
                    put_w(&ctx.all, w, &mut entry);
                }
            }
        }
        _ => {}
    }
    closure.extend(entry.iter().cloned());
    let (mut has_sh, mut spawn_bin, mut gate_bin, mut hc_bin) = (false, false, false, false);
    for p in &entry {
        let is_sh = ext(p, "sh");
        let is_rs =
            ext(p, "rs") && p.starts_with("crates/") && p.split('/').nth(2) == Some("tests");
        if !is_sh && !is_rs {
            continue;
        }
        let Ok(t) = fs::read_to_string(ctx.root.join(p)) else {
            continue;
        };
        for tok in t.split(|ch: char| ch.is_whitespace() || r#""'(),;=|&`\{}[]"#.contains(ch)) {
            for pref in REF_PREFS.split(' ') {
                if let Some(i) = tok.find(pref) {
                    put_w(&ctx.all, &tok[i..], closure);
                }
            }
        }
        if is_sh {
            has_sh = true;
            spawn_bin |= SPAWN_MARKS.split(' ').any(|m| t.contains(m));
            gate_bin |= t.contains("SPAWN_GATE_BIN");
            hc_bin |= t.contains("spawn-hc") || t.contains("bb_herdr_setup");
        } else {
            hc_bin |= t.contains("spawn-hc");
        }
    }
    if has_sh {
        add_p(&ctx.all, SH_LEAVES, |x| !is_prose(x), &mut leaf);
    }
    if hc_bin || spawn_bin {
        add_p(&ctx.all, HC_DIRS, |x| !is_prose(x), &mut leaf);
    }
    if spawn_bin {
        add_p(&ctx.all, "crates/spawn-cli/src/", is_prod_src, closure);
    }
    if spawn_bin || gate_bin {
        for r in &node.relations {
            if r.kind == RelationKind::DependsOn
                && r.target != "cap-workspace-toolchain"
                && let Some(dep) = ctx.by_id.get(r.target.as_str())
            {
                seed_owned(dep, closure);
            }
        }
    }
    let manifest = seed_corpus(&ctx.all, (k, c), closure, ts, &mut leaf);
    (leaf, manifest)
}

fn seed_corpus(
    all: &FileSet,
    (k, c): (&str, &str),
    closure: &mut FileSet,
    ts: &mut FileSet,
    leaf: &mut FileSet,
) -> bool {
    let ok = |p: &str| !is_prose(p);
    if k == "check" && c == "clippy" {
        add_p(all, "crates/", ok, closure);
        add_p(all, "crates/", ok, ts);
        put_w(all, CARGO_ROOT, closure);
    } else if k == "scenario" && c == "check-code-health" {
        add_p(all, HEALTH_PREFS, ok, leaf);
        put_w(all, "Cargo.toml Cargo.lock", leaf);
    } else if (k == "scenario" && c == "check-web")
        || (k == "test" && c.contains("scripts/web-e2e.sh"))
    {
        add_p(all, "web/", ok, closure);
        put_w(all, "rsi/scenarios/web-dependencies-reviewed", closure);
        if k == "scenario" {
            add_p(all, WEB_EXTRA, |_| true, leaf);
        }
    } else if k == "test" && c.contains("scripts/check-docs.py") {
        leaf.extend(
            all.iter()
                .filter(|p| p.starts_with("docs/") || ext(p, "md"))
                .cloned(),
        );
        put_w(all, DOCS_CODE, leaf);
        add_p(all, DOCS_DIRS, |_| true, leaf);
        for p in all
            .iter()
            .filter(|p| p.starts_with("web/") && ext(p, "sha256"))
        {
            if let Some((dir, _)) = p.rsplit_once('/') {
                add_p(all, &format!("{dir}/"), |_| true, leaf);
            }
        }
        return true;
    } else if k == "test" && (c.contains("--test features_sync") || c.contains("--test help")) {
        add_p(all, TRUTH_DIRS, ok, leaf);
        put_w(all, "docs/feature-map/registry.json", leaf);
        return true;
    } else if k == "test" && c.contains("feature_map::tests::registry") {
        put_w(all, "docs/feature-map/registry.json", leaf);
        return true;
    } else if k == "test" && c.contains("-p spawn-core") && !c.contains("--") {
        add_p(all, "crates/", ok, leaf);
        put_w(all, "docs/api.md", leaf);
    }
    false
}

fn close_hash(
    ctx: &Ctx<'_>,
    hdr: &str,
    mut closure: FileSet,
    ts: &FileSet,
    mut leaf: (FileSet, bool),
    cache: &mut HashMap<String, String>,
) -> Result<Sha256, String> {
    let mut q: VecDeque<_> = closure.iter().cloned().collect();
    let mut seen_u = BTreeSet::new();
    while let Some(cur) = q.pop_front() {
        let lists: &[&Adj<'_>] = if is_test_only_path(&cur) || ts.contains(&cur) {
            &[&ctx.prod, &ctx.extra]
        } else {
            &[&ctx.prod]
        };
        for m in lists {
            for &(nxt, via) in m.get(cur.as_str()).into_iter().flatten() {
                if closure.insert(nxt.into()) {
                    q.push_back(nxt.into());
                }
                if let Some(v) = via {
                    leaf.0.insert(v.into());
                }
            }
        }
        if let Some(uid) = ctx.g.files.get(&cur).and_then(|f| f.unit.as_deref()) {
            let mut uq = VecDeque::from([uid]);
            while let Some(id) = uq.pop_front() {
                if seen_u.insert(id)
                    && let Some(u) = ctx.units.get(id)
                    && u.kind == UnitKind::CargoPackage
                {
                    let pref = format!("{}/src/", u.root.trim_end_matches('/'));
                    for p in &ctx.all {
                        if p.starts_with(&pref) && is_prod_src(p) && closure.insert(p.clone()) {
                            q.push_back(p.clone());
                        }
                    }
                    uq.extend(u.declared_units.iter().map(String::as_str));
                }
            }
        }
    }
    let cli_tests = ts.iter().any(|p| p.starts_with("crates/spawn-cli/"));
    for uid in seen_u {
        if let Some(u) = ctx.units.get(uid) {
            push_manifests(&ctx.all, u, cli_tests, &mut closure);
        }
    }
    closure.extend(leaf.0);
    let mut pre = hdr.to_string();
    for rel in &closure {
        if !ctx.all.contains(rel) {
            continue;
        }
        if !cache.contains_key(rel) {
            cache.insert(rel.clone(), sha256_file_hex(&ctx.root.join(rel))?);
        }
        let _ = writeln!(pre, "{}:{rel}\0{}", rel.len(), cache[rel]);
    }
    if leaf.1 {
        pre.push_str("manifest\n");
        for rel in &ctx.all {
            let _ = writeln!(pre, "{}:{rel}", rel.len());
        }
    }
    Ok(Sha256::of(pre.as_bytes()))
}

/// Compute deterministic `spawn-feature-input-closure-v3` digests for every
/// runnable capability/subsystem in `registry` at `root`.
pub(crate) fn compute_feature_input_digests(
    root: &Path,
    registry: &FeatureRegistry,
    g: &CodeGraph,
) -> Result<BTreeMap<String, Sha256>, String> {
    let (mut prod, mut extra): (Adj<'_>, Adj<'_>) = Default::default();
    for e in &g.edges {
        if e.from == e.to {
            continue;
        }
        let t = (e.to.as_str(), e.via.as_deref());
        let is_t = e.kind.is_structural();
        if is_t && (is_test_only_path(&e.from) || is_test_only_path(&e.to))
            || !is_t && e.scope == Scope::Test
        {
            extra.entry(&e.from).or_default().push(t);
        } else if !is_t {
            prod.entry(&e.from).or_default().push(t);
        }
    }
    let (mut all, b) = (FileSet::new(), CompiledBoundary::new(&registry.boundary));
    let by_id = registry.features.iter().map(|f| (&*f.id, f)).collect();
    walk(root, "", &b, &mut all);
    let units = g.units.iter().map(|u| (&*u.id, u)).collect();
    let ctx = Ctx {
        root,
        all,
        by_id,
        g,
        units,
        prod,
        extra,
    };
    let (mut cache, mut out) = (HashMap::new(), BTreeMap::new());
    for node in &registry.features {
        let Some((k, c)) = node.verification().and_then(|v| v.check.run_parts()) else {
            continue;
        };
        let (mut closure, mut ts) = (FileSet::new(), FileSet::new());
        let mut leaf = seed_check(&ctx, node, k, c, &mut closure, &mut ts);
        seed_owned(node, &mut leaf.0);
        let id = &node.id;
        let hdr = format!(
            "{MAGIC}\n{}:{id}\n{}\n",
            id.len(),
            baseline_check_digest(k, c)
        );
        out.insert(
            id.clone(),
            close_hash(&ctx, &hdr, closure, &ts, leaf, &mut cache)?,
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
