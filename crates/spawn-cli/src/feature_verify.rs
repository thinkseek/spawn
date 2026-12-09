//! `spawn features verify`: run the registry's checks on an exported commit, judge
//! them fail-closed, sign the results as a gate baseline and store it in PG.

use std::collections::BTreeMap;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use spawn_core::coord::{BaselineAttestationStatement as Statement, BaselineCheckResult, Sha256};
use spawn_core::feature_coverage::FeatureCheck;

use crate::coord_store::keys::{load_signing_key, verify_ed25519_raw};
use crate::missions::TempDirGuard;

const USAGE: &str = "usage: spawn features verify --commit <sha> [--repo <path>] [--mission <id>] [--only <id>]... [--signer <id>] [--key <path>] [--dry-run]";
const FLAGS: &str = "--commit --repo --mission --only --signer --key";
const SCHEMA_UPGRADE: &str = "check-schema-upgrade";
const NEEDS: &str = "# needs: controller:";

type Selected = Vec<(String, &'static str, String)>;
type Results = Result<Vec<BaselineCheckResult>, String>;

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn git(repo: &Path, args: &[&str]) -> Option<String> {
    let mut git = Command::new("git");
    let out = git.arg("-C").arg(repo).args(args).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    out.status.success().then_some(text)
}

fn export_tree(repo: &Path, commit: &str, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(err)?;
    let script = r#"git -C "$2" archive -o "$3.tar" "$1" && tar -xf "$3.tar" -C "$3""#;
    let mut sh = Command::new("sh");
    sh.args(["-c", script, "sh", commit]);
    let status = sh.arg(repo).arg(dest).status();
    let ok = status.is_ok_and(|status| status.success());
    ok.then_some(()).ok_or(format!("export of {commit} failed"))
}

/// The gate's `verifier_digest`, as `integrate` binds it: `sha256("spawn-gate-verifier-v1"
/// || tree_sha256_v1(rsi/scenarios) || sha256(resolve_gate_script(scripts/rsi/gate.sh)))`.
fn verifier_digest(tree: &Path) -> Result<Sha256, String> {
    let scenarios = tree.join("rsi/scenarios");
    let gate = crate::integrate::resolve_gate_script(&tree.join("scripts/rsi/gate.sh"), &scenarios);
    let inputs = json!({ "scenarios_sha256": spawn_cas::scenarios_sha256(&scenarios) });
    let env = json!({ "gate_script_sha256": crate::feature_landings::sha256_file_hex(&gate)? });
    crate::integrate::resolve_gate_verifier_digest(&inputs, &env)
}

fn select(registry: &[u8], only: &[String]) -> Result<Selected, String> {
    let doc: Value = serde_json::from_slice(registry).map_err(err)?;
    let mut selected = Vec::new();
    let nodes = doc["features"].as_array().into_iter().flatten();
    let checks = nodes.filter_map(|n| Some((n["id"].as_str()?, n["verification"].get("check")?)));
    for (id, check) in checks {
        let check: FeatureCheck = serde_json::from_value(check.clone()).map_err(err)?;
        let wanted = only.is_empty() || only.iter().any(|wanted| wanted == id);
        if let Some((kind, text)) = check.run_parts().filter(|_| wanted) {
            selected.push((id.to_string(), kind, text.to_string()));
        }
    }
    match only.iter().find(|w| !selected.iter().any(|s| &s.0 == *w)) {
        Some(missing) => Err(format!("--only {missing}: no runnable verification")),
        None => Ok(selected),
    }
}

/// Fail-closed: exit 0, plus passed `cargo test`/`node --test` tests or no vacuous skip.
fn judge(kind: &str, check: &str, exit: i32, output: &str) -> (bool, u32) {
    let cargo = kind == "test" && check.contains("cargo test");
    let node = kind == "test" && check.contains("node --test");
    let count = |marker: &str| {
        let rest = output.lines().filter_map(|line| line.split(marker).nth(1));
        let counts = rest.filter_map(|r| r.split_whitespace().next()?.parse::<u32>().ok());
        counts.fold(0, u32::saturating_add)
    };
    let cargo_tests = u32::from(cargo) * count("test result: ok. ");
    let node_tests = count("# pass ").saturating_add(count("ℹ pass "));
    let tests = cargo_tests.saturating_add(u32::from(node) * node_tests);
    let vacuous = output.lines().any(|line| {
        let line = line.trim();
        line == "not run" || line.ends_with(": not run") || line.contains("nothing to check")
    });
    let substantive = if cargo || node { tests > 0 } else { !vacuous };
    (exit == 0 && substantive, tests)
}

fn run(tree: &Path, argv: &[String], base: Option<&Path>) -> Result<(i32, Vec<u8>), String> {
    let wrap = r#"exec 2>&1; exec timeout --kill-after=30 3600 sh "$@""#;
    let mut command = Command::new("sh");
    command.args(["-c", wrap, "sh"]).args(argv);
    command.current_dir(tree).stdin(Stdio::null());
    command.env_remove("SPAWN_BASELINE_TREE");
    if let Some(base) = base {
        command.env("SPAWN_BASELINE_TREE", base);
    }
    let out = command.output().map_err(err)?;
    Ok((out.status.code().unwrap_or(-1), out.stdout))
}

/// Merge `fresh` into `row` if it is this key's, for the same commit/registry/verifier/signer.
fn merge(row: &Value, fresh: Statement, pubkey: &[u8; 32]) -> Result<Statement, String> {
    let (text, signature) = (row["statement"].as_str(), row["signature"].as_str());
    let Some(text) = text else { return Ok(fresh) };
    let old = Statement::decode(text.as_bytes()).map_err(err)?;
    let mut trust = spawn_core::coord::TrustPolicy::default();
    trust.insert_gate_key(old.signer.as_str(), *pubkey);
    trust.insert_gate_verifier_digest(old.signer.as_str(), old.verifier_digest);
    if !old.verify_trusted(signature.unwrap_or_default(), &trust, verify_ed25519_raw) {
        return Err("stored attestation signature does not verify under this key".into());
    }
    let key = |s: &Statement| (s.commit.clone(), s.registry_digest, s.verifier_digest);
    if key(&old) != key(&fresh) || old.signer != fresh.signer {
        return Err("stored attestation names another commit, registry, verifier or signer".into());
    }
    let mut by_id: BTreeMap<_, _> = old.results.into_iter().map(|r| (r.id.clone(), r)).collect();
    by_id.extend(fresh.results.into_iter().map(|r| (r.id.clone(), r)));
    let results = by_id.into_values().collect();
    Ok(Statement { results, ..fresh })
}

/// Run checks in `<work>/tree` from a controller export whose `# needs: controller:` paths
/// link to `repo`'s, as the gate does; schema-upgrade and web checks see the parent tree.
fn run_checks(repo: &Path, commit: &str, work: &Path, all: &Selected) -> Results {
    let (tree, base, ctl) = (work.join("tree"), work.join("base"), work.join("ctl"));
    let abs = repo.canonicalize().map_err(err)?;
    export_tree(repo, commit, &ctl)?;
    let nm = abs.join("web/node_modules");
    if nm.is_dir() {
        let _ = symlink(&nm, tree.join("web/node_modules"));
    }
    let needs_base = |c: &str| matches!(c, SCHEMA_UPGRADE | "check-web");
    let rev = format!("{commit}^");
    let parent = git(repo, &["rev-parse", "--verify", "-q", &rev]);
    if let Some(parent) = parent.filter(|_| all.iter().any(|s| needs_base(&s.2))) {
        export_tree(repo, &parent, &base)?;
    }
    let base_arg: &Path = if base.exists() { &base } else { &tree };
    let mut results = Vec::new();
    for (id, kind, check) in all {
        let prefix = if *kind == "check" { "check-" } else { "" };
        let script = format!("rsi/scenarios/{prefix}{check}.sh");
        let text = std::fs::read_to_string(tree.join(&script)).unwrap_or_default();
        for need in text.lines().filter_map(|l| l.strip_prefix(NEEDS)) {
            let need = need.trim_end_matches('/');
            let _ = symlink(abs.join(need), ctl.join(need));
        }
        let staged = match check
            .strip_prefix("nightly/")
            .filter(|_| *kind == "scenario")
        {
            Some(rest) => {
                let top = format!(
                    "rsi/scenarios/check-nightly-{}-run.sh",
                    rest.replace('/', "-")
                );
                std::fs::copy(ctl.join(&script), ctl.join(&top)).map_err(err)?;
                top
            }
            None => script,
        };
        let mut argv = vec![ctl.join(staged).display().to_string()];
        if *kind == "test" {
            argv = vec!["-c".into(), check.clone()];
        }
        let (exit, output) = run(&tree, &argv, needs_base(check).then_some(base_arg))?;
        let (passed, tests) = judge(kind, check, exit, &String::from_utf8_lossy(&output));
        eprintln!("{id}: passed={passed} exit={exit} tests={tests}");
        results.push(BaselineCheckResult {
            id: id.clone(),
            check_digest: spawn_core::coord::baseline_check_digest(kind, check),
            exit,
            passed,
            tests,
            output_digest: Sha256::of(&output),
        });
    }
    results.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(results)
}

pub(crate) fn cmd_verify(args: &[String]) -> Result<i32, String> {
    let (mut flags, mut dry_run) = (BTreeMap::<&str, Vec<String>>::new(), false);
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        dry_run |= flag == "--dry-run";
        if flag != "--dry-run" {
            let value = rest.next().filter(|_| FLAGS.split(' ').any(|f| f == flag));
            let values = flags.entry(flag.as_str()).or_default();
            values.push(value.ok_or(USAGE)?.clone());
        }
    }
    let only = flags.remove("--only").unwrap_or_default();
    let flag = |name: &str| flags.get(name).and_then(|values| values.last().cloned());
    let env = crate::config::env_value;
    let repo = PathBuf::from(flag("--repo").unwrap_or_else(|| ".".into()));
    let wanted = format!("{}^{{commit}}", flag("--commit").ok_or(USAGE)?);
    let commit = git(&repo, &["rev-parse", "--verify", &wanted]).ok_or(wanted)?;
    let signer = flag("--signer").or_else(|| env("SPAWN_GATE_VERIFIER"));
    let key = flag("--key").or_else(|| env("SPAWN_GATE_SIGNING_KEY_FILE"));
    let mission = flag("--mission").and_then(|m| m.parse::<i64>().ok());
    let signing = match (dry_run, mission, &signer, key) {
        (true, ..) => None,
        (false, Some(m), Some(_), Some(k)) => Some((m, load_signing_key(Path::new(&k))?)),
        _ => return Err(format!("--mission, --signer and --key sign\n{USAGE}")),
    };
    let work = TempDirGuard::create("spawn-baseline")?;
    let tree = work.path.join("tree");
    export_tree(&repo, &commit, &tree)?;
    let registry = std::fs::read(tree.join("docs/feature-map/registry.json")).map_err(err)?;
    let signer = spawn_core::coord::Text::new(signer.unwrap_or("dry-run".into()));
    let statement = Statement {
        commit: spawn_core::id::CommitId::new(commit.clone()).map_err(err)?,
        registry_digest: Sha256::of(&registry),
        verifier_digest: verifier_digest(&tree)?,
        signer: signer.map_err(err)?,
        results: run_checks(&repo, &commit, &work.path, &select(&registry, &only)?)?,
    };
    let code = i32::from(statement.results.iter().any(|r| !r.passed));
    let Some((mission, key)) = signing else {
        println!("{}", serde_json::to_string(&statement).map_err(err)?);
        return Ok(code);
    };
    let store = crate::config::open_store()?;
    let row = store.feature_attestation_get(mission, &commit);
    let row = row.map_err(err)?.filter(|_| !only.is_empty());
    let statement = merge(&row.unwrap_or_default(), statement, &key.public_key().0)?;
    let text = String::from_utf8(statement.encode().map_err(err)?).map_err(err)?;
    let signature = key.sign_b64u(text.as_bytes());
    let stored = store.feature_attestation_upsert(mission, &commit, &text, &signature);
    stored.map_err(err)?;
    println!("{text}");
    Ok(code)
}

#[cfg(test)]
mod tests;
