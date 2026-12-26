//! `spawn features verify`: run registry checks on an exported commit, judge
//! fail-closed, sign as a gate baseline, and store in PG.

use std::collections::BTreeMap;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use spawn_core::coord::{
    BaselineAttestationStatement as Statement, BaselineCheckResult, Sha256, TrustPolicy,
    baseline_check_digest,
};
use spawn_core::feature_coverage::FeatureCheck;
use spawn_node_proto::SigningKey;

use crate::coord_store::keys::{load_signing_key, verify_ed25519_raw};
use crate::missions::TempDirGuard;

const USAGE: &str = "usage: spawn features verify --commit <sha> [--repo <path>] [--mission <id>] [--only <id>]... [--signer <id>] [--key <path>] [--gate <scenarios-dir>] [--incremental] [--dry-run]";
const FLAGS: &str = "--commit --repo --mission --only --signer --key --gate";
const SCHEMA_UPGRADE: &str = "check-schema-upgrade";
const NEEDS: &str = "# needs: controller:";

type Selected = Vec<(String, &'static str, String)>;
type Results = Result<Vec<BaselineCheckResult>, String>;

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn git(repo: &Path, args: &[&str]) -> Option<String> {
    let out = crate::sources::controller_git()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn export_tree(repo: &Path, commit: &str, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(err)?;
    let mut tar = dest.as_os_str().to_owned();
    tar.push(".tar");
    let ok = crate::sources::controller_git()
        .args(["-C", &repo.display().to_string(), "archive", "-o"])
        .arg(&tar)
        .arg(commit)
        .status()
        .is_ok_and(|s| s.success())
        && Command::new("tar")
            .arg("-xf")
            .arg(&tar)
            .arg("-C")
            .arg(dest)
            .status()
            .is_ok_and(|s| s.success());
    ok.then_some(())
        .ok_or_else(|| format!("export of {commit} failed"))
}

fn gate_controller_root(scenarios: &Path) -> Option<&Path> {
    scenarios
        .parent()
        .filter(|r| r.ends_with("rsi"))
        .and_then(Path::parent)
}

fn web_deps_lock_sha(tree: &Path) -> Option<String> {
    let pkg = crate::feature_landings::sha256_file_hex(&tree.join("web/package.json")).ok()?;
    let lock = crate::feature_landings::sha256_file_hex(&tree.join("web/pnpm-lock.yaml")).ok()?;
    let mut preimage = format!("{pkg}\n{lock}\n");
    let ws = tree.join("web/pnpm-workspace.yaml");
    if ws.is_file() {
        preimage.push_str(&crate::feature_landings::sha256_file_hex(&ws).ok()?);
        preimage.push('\n');
    }
    Some(
        Sha256::of(preimage.as_bytes())
            .to_string()
            .strip_prefix("sha256:")?
            .to_string(),
    )
}

fn web_modules_lock_matches(nm: &Path, tree: &Path) -> bool {
    let Ok(want) = std::fs::read(tree.join("web/pnpm-lock.yaml")) else {
        return true;
    };
    std::fs::read(nm.join(".pnpm/lock.yaml")).is_ok_and(|got| got == want)
}

fn cached_web_node_modules(cache_root: &Path, lock_sha: &str, tree: &Path) -> Option<PathBuf> {
    let slot = cache_root.join("web-deps").join(lock_sha);
    let nm = slot.join("node_modules");
    (slot.join(".complete").is_file() && nm.is_dir() && web_modules_lock_matches(&nm, tree))
        .then(|| std::fs::canonicalize(&nm).unwrap_or(nm))
}

fn default_web_cache_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = crate::config::env_value("SPAWN_RELEASE_CACHE_DIR") {
        roots.push(PathBuf::from(dir));
    }
    if let Some(home) = crate::config::env_value("HOME") {
        roots.push(PathBuf::from(home).join(".cache/spawn/release-cache"));
    }
    roots.push(PathBuf::from("/data01/spawn-release-cache"));
    roots
}

fn resolve_web_node_modules(
    abs: &Path,
    gate: Option<&Path>,
    tree: &Path,
    env_nm: Option<&str>,
    cache_roots: &[PathBuf],
) -> Option<PathBuf> {
    if !tree.join("web").is_dir() {
        return None;
    }
    let repo_nm = abs.join("web/node_modules");
    if repo_nm.is_dir() {
        return Some(repo_nm);
    }
    if let Some(ctl_nm) = gate
        .and_then(gate_controller_root)
        .map(|c| c.join("web/node_modules"))
        .filter(|p| p.is_dir())
    {
        return Some(ctl_nm);
    }
    if let Some(p) = env_nm
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir() && web_modules_lock_matches(p, tree))
    {
        return Some(std::fs::canonicalize(&p).unwrap_or(p));
    }
    let lock_sha = web_deps_lock_sha(tree)?;
    cache_roots
        .iter()
        .find_map(|root| cached_web_node_modules(root, &lock_sha, tree))
}

fn verifier_digest(tree: &Path, scenarios: &Path) -> Result<Sha256, String> {
    let ctl_gate = gate_controller_root(scenarios)
        .map(|c| c.join("scripts/rsi/gate.sh"))
        .filter(|g| g.is_file());
    let default_gate = ctl_gate.unwrap_or_else(|| tree.join("scripts/rsi/gate.sh"));
    let gate = crate::integrate::resolve_gate_script(&default_gate, scenarios);
    let inputs = json!({ "scenarios_sha256": spawn_cas::scenarios_sha256(scenarios) });
    let env = json!({ "gate_script_sha256": crate::feature_landings::sha256_file_hex(&gate)? });
    crate::integrate::resolve_gate_verifier_digest(&inputs, &env)
}

fn select(registry: &[u8], only: &[String]) -> Result<Selected, String> {
    let doc: Value = serde_json::from_slice(registry).map_err(err)?;
    let mut selected = Vec::new();
    for (id, check) in doc["features"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| Some((n["id"].as_str()?, n["verification"].get("check")?)))
    {
        let check: FeatureCheck = serde_json::from_value(check.clone()).map_err(err)?;
        if (only.is_empty() || only.iter().any(|w| w == id))
            && let Some((kind, text)) = check.run_parts()
        {
            selected.push((id.to_string(), kind, text.to_string()));
        }
    }
    match only.iter().find(|w| !selected.iter().any(|s| &s.0 == *w)) {
        Some(missing) => Err(format!("--only {missing}: no runnable verification")),
        None => Ok(selected),
    }
}

fn judge(kind: &str, check: &str, exit: i32, output: &str) -> (bool, u32) {
    let (cargo, node) = (
        kind == "test" && check.contains("cargo test"),
        kind == "test" && check.contains("node --test"),
    );
    let count = |marker: &str| {
        output
            .lines()
            .filter_map(|l| {
                l.split(marker)
                    .nth(1)?
                    .split_whitespace()
                    .next()?
                    .parse::<u32>()
                    .ok()
            })
            .fold(0, u32::saturating_add)
    };
    let tests = (u32::from(cargo) * count("test result: ok. ")).saturating_add(
        u32::from(node) * count("# pass ").saturating_add(u32::from(node) * count("ℹ pass ")),
    );
    let vacuous = output.lines().any(|l| {
        let l = l.trim();
        l == "not run" || l.ends_with(": not run") || l.contains("nothing to check")
    });
    (
        exit == 0 && if cargo || node { tests > 0 } else { !vacuous },
        tests,
    )
}

fn run(tree: &Path, argv: &[String], base: Option<&Path>) -> Result<(i32, Vec<u8>), String> {
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        r#"exec 2>&1; exec timeout --kill-after=30 3600 sh "$@""#,
        "sh",
    ])
    .args(argv)
    .current_dir(tree)
    .stdin(Stdio::null());
    scenario_env(&mut cmd, crate::config::env_value("SPAWN_BIN"));
    if let Some(base) = base {
        cmd.env("SPAWN_BASELINE_TREE", base);
    }
    let out = cmd.output().map_err(err)?;
    Ok((out.status.code().unwrap_or(-1), out.stdout))
}

pub(super) const SCENARIO_ENV_STRIP: &[&str] = &[
    "SPAWN_BASELINE_TREE",
    "SPAWN_SERVE_LOCAL_OPEN",
    "SPAWN_SERVE_OPEN_NETWORKS",
    "SPAWN_WORKSPACE_BACKEND",
    "SPAWN_D6_TMPFS_ROOT",
    "SPAWN_DEFAULT_ENGINE",
    "SPAWN_ENGINES",
    "SPAWN_DEFAULT_MODEL_LABEL",
    "SPAWN_AGY_MODEL",
    "SPAWN_CLAUDE_MODEL",
    "SPAWN_ENGINE",
    "SPAWN_MODEL",
    "SPAWN_GATEWAY_SESSIONS",
    "SPAWN_GATE_PG_BIN",
    "SPAWN_GATE_PG_IMAGE",
];

fn scenario_env(command: &mut Command, spawn_bin: Option<String>) {
    for k in SCENARIO_ENV_STRIP {
        command.env_remove(k);
    }
    if spawn_bin.is_none_or(|b| b.trim().is_empty())
        && let Ok(exe) = std::env::current_exe()
    {
        command.env("SPAWN_BIN", std::fs::canonicalize(&exe).unwrap_or(exe));
    }
}

fn merge(row: &Value, fresh: Statement, pubkey: &[u8; 32]) -> Result<Statement, String> {
    let Some(text) = row["statement"].as_str() else {
        return Ok(fresh);
    };
    let old = Statement::decode(text.as_bytes()).map_err(err)?;
    let mut trust = spawn_core::coord::TrustPolicy::default();
    trust.insert_gate_key(old.signer.as_str(), *pubkey);
    trust.insert_gate_verifier_digest(old.signer.as_str(), old.verifier_digest);
    if !old.verify_trusted(
        row["signature"].as_str().unwrap_or_default(),
        &trust,
        verify_ed25519_raw,
    ) {
        return Err("stored attestation signature does not verify under this key".into());
    }
    let key = |s: &Statement| (s.commit.clone(), s.registry_digest, s.verifier_digest);
    if key(&old) != key(&fresh) || old.signer != fresh.signer {
        return Err("stored attestation names another commit, registry, verifier or signer".into());
    }
    let fresh_ids: std::collections::BTreeSet<&str> =
        fresh.results.iter().map(|r| r.id.as_str()).collect();
    let carried = old
        .results
        .iter()
        .any(|r| !fresh_ids.contains(r.id.as_str()));
    let issued_at_ms = if carried {
        match (old.issued_at_ms, fresh.issued_at_ms) {
            (Some(o), Some(f)) => Some(o.min(f)),
            (o, _) => o,
        }
    } else {
        fresh.issued_at_ms
    };
    let mut by_id: BTreeMap<_, _> = old.results.into_iter().map(|r| (r.id.clone(), r)).collect();
    by_id.extend(fresh.results.into_iter().map(|r| (r.id.clone(), r)));
    Ok(Statement {
        issued_at_ms,
        results: by_id.into_values().collect(),
        ..fresh
    })
}

fn compute_input_digests(
    tree: &Path,
    incremental: bool,
) -> Result<BTreeMap<String, Sha256>, String> {
    let reg_path = tree.join("docs/feature-map/registry.json");
    let parsed = match crate::feature_inventory::load_registry(&reg_path) {
        Ok(reg) => reg,
        Err(e) if incremental => return Err(e),
        Err(_) => return Ok(BTreeMap::new()),
    };
    let (graph, _) = crate::feature_inventory::build_code_graph(tree, &parsed.boundary)?;
    crate::feature_closure::compute_feature_input_digests(tree, &parsed, &graph)
}

fn build_incremental_trust(
    signer: Option<&str>,
    key: Option<&SigningKey>,
    verifier: Sha256,
) -> Result<TrustPolicy, String> {
    let mut trust = crate::coord_cli::configured_trust_policy()?.unwrap_or_default();
    if let (Some(s), Some(k)) = (signer, key) {
        trust.insert_gate_key(s, k.public_key().0);
        trust.insert_gate_verifier_digest(s, verifier);
    }
    if trust.gate_keys.is_empty() {
        return Err(
            "incremental verification requires configured trust anchors or --signer/--key".into(),
        );
    }
    Ok(trust)
}

type IncBest = BTreeMap<(String, Sha256, Sha256), ((i64, i64, bool), String, BaselineCheckResult)>;
type VerifyFlags<'a> = (BTreeMap<&'a str, Vec<String>>, bool, bool);

fn partition_incremental(
    rows: &[Value],
    selected: Selected,
    input_digests: &BTreeMap<String, Sha256>,
    trust: &TrustPolicy,
    verifier: Sha256,
    now_ms: i64,
) -> (Vec<BaselineCheckResult>, Selected) {
    let max_issued = now_ms.saturating_add(crate::serve::feature_map::MAX_FUTURE_CLOCK_SKEW_MS);
    let mut best: IncBest = BTreeMap::new();
    for row in rows {
        let (Some(text), Some(sig), Some(row_commit)) = (
            row.get("statement").and_then(Value::as_str),
            row.get("signature").and_then(Value::as_str),
            row.get("commit").and_then(Value::as_str),
        ) else {
            continue;
        };
        let Ok(st) = Statement::decode(text.as_bytes()) else {
            continue;
        };
        if st.commit.as_str() != row_commit
            || st.verifier_digest != verifier
            || !st.verify_trusted(sig, trust, verify_ed25519_raw)
        {
            continue;
        }
        let Some(issued_at_ms) = st.issued_at_ms.filter(|&ts| ts <= max_issued) else {
            continue;
        };
        let at_ms = row["at_ms"].as_i64().unwrap_or(i64::MIN);
        for res in st.results {
            let Some(got_in) = res.input_digest else {
                continue;
            };
            let key = (res.id.clone(), res.check_digest, got_in);
            let rank = (issued_at_ms, at_ms, !res.passed);
            if best.get(&key).is_none_or(|(prev, ..)| rank > *prev) {
                best.insert(key, (rank, st.commit.as_str().to_string(), res));
            }
        }
    }
    let (mut reused, mut to_run) = (Vec::new(), Vec::new());
    for (id, kind, check) in selected {
        let cd = baseline_check_digest(kind, &check);
        if let Some(d) = input_digests.get(&id).copied()
            && let Some((_, commit, res)) = best.get(&(id.clone(), cd, d))
            && res.passed
        {
            let short = commit.get(..12).unwrap_or(commit);
            eprintln!("{id}: reused input_digest={d} from {short}");
            reused.push(res.clone());
        } else {
            to_run.push((id, kind, check));
        }
    }
    (reused, to_run)
}

fn run_checks(
    repo: &Path,
    commit: &str,
    work: &Path,
    gate: Option<&Path>,
    all: &[(String, &'static str, String)],
    input_digests: &BTreeMap<String, Sha256>,
) -> Results {
    if all.is_empty() {
        return Ok(Vec::new());
    }
    let (tree, base, ctl) = (work.join("tree"), work.join("base"), work.join("ctl"));
    let abs = repo.canonicalize().map_err(err)?;
    if gate.is_none() {
        export_tree(repo, commit, &ctl)?;
    }
    let env_nm = crate::config::env_value("SPAWN_WEB_NODE_MODULES");
    let cache_roots = default_web_cache_roots();
    let web_nm = resolve_web_node_modules(&abs, gate, &tree, env_nm.as_deref(), &cache_roots);
    if let Some(nm) = &web_nm {
        let _ = symlink(nm, tree.join("web/node_modules"));
    }
    let scenarios = gate.map_or_else(|| ctl.join("rsi/scenarios"), Path::to_path_buf);
    let script_name =
        |k: &str, c: &str| format!("{}{c}.sh", if k == "check" { "check-" } else { "" });
    let text = |k: &str, c: &str| {
        std::fs::read_to_string(scenarios.join(script_name(k, c))).unwrap_or_default()
    };
    let needs_base = |k: &str, c: &str| {
        matches!(c, SCHEMA_UPGRADE | "check-web")
            || (gate.is_some() && text(k, c).contains("SPAWN_BASELINE_TREE"))
    };
    if let Some(parent) = git(
        repo,
        &["rev-parse", "--verify", "-q", &format!("{commit}^")],
    )
    .filter(|_| all.iter().any(|s| needs_base(s.1, &s.2)))
    {
        export_tree(repo, &parent, &base)?;
    }
    let base_arg: &Path = if base.exists() { &base } else { &tree };
    let mut results = Vec::new();
    for (id, kind, check) in all {
        if gate.is_none() {
            for need in text(kind, check)
                .lines()
                .filter_map(|l| l.strip_prefix(NEEDS))
            {
                let need = need.trim_end_matches('/');
                let src = if need == "web/node_modules" {
                    web_nm.clone().unwrap_or_else(|| abs.join(need))
                } else {
                    abs.join(need)
                };
                let _ = symlink(src, ctl.join(need));
            }
        }
        let script = scenarios.join(script_name(kind, check));
        let staged = match check.strip_prefix("nightly/").filter(|_| {
            *kind == "scenario" && gate.is_none() && !text(kind, check).contains("/../../..")
        }) {
            Some(rest) => {
                let top =
                    scenarios.join(format!("check-nightly-{}-run.sh", rest.replace('/', "-")));
                std::fs::copy(&script, &top).map_err(err)?;
                top
            }
            None => script,
        };
        if gate.is_some() && *kind != "test" && !staged.is_file() {
            return Err(format!("{id}: no scenario at {}", staged.display()));
        }
        let argv = if *kind == "test" {
            vec!["-c".into(), check.clone()]
        } else {
            vec![staged.display().to_string()]
        };
        let (exit, output) = run(&tree, &argv, needs_base(kind, check).then_some(base_arg))?;
        let (passed, tests) = judge(kind, check, exit, &String::from_utf8_lossy(&output));
        eprintln!("{id}: passed={passed} exit={exit} tests={tests}");
        results.push(BaselineCheckResult {
            id: id.clone(),
            check_digest: baseline_check_digest(kind, check),
            exit,
            passed,
            tests,
            output_digest: Sha256::of(&output),
            input_digest: input_digests.get(id).copied(),
        });
    }
    results.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(results)
}

fn resolve_gate(
    explicit: Option<String>,
    tree: &Path,
    mission_gate: impl FnOnce() -> Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    match explicit {
        Some(dir) => std::fs::canonicalize(&dir)
            .map(Some)
            .map_err(|e| format!("--gate {dir}: {e}")),
        None if tree.join("rsi/scenarios").is_dir() => Ok(None),
        None => Ok(mission_gate()),
    }
}

fn parse_verify_flags(args: &[String]) -> Result<VerifyFlags<'_>, String> {
    let (mut flags, mut dry_run, mut incremental) =
        (BTreeMap::<&str, Vec<String>>::new(), false, false);
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--dry-run" => dry_run = true,
            "--incremental" => incremental = true,
            other => {
                let value = rest.next().filter(|_| FLAGS.split(' ').any(|f| f == other));
                flags
                    .entry(other)
                    .or_default()
                    .push(value.ok_or(USAGE)?.clone());
            }
        }
    }
    Ok((flags, dry_run, incremental))
}

fn resolve_incremental_runs(
    store: Option<&spawn_postgres::PostgresStore>,
    mission: Option<i64>,
    auth: Option<(&str, &SigningKey)>,
    selected: Selected,
    input_digests: &BTreeMap<String, Sha256>,
    verifier: Sha256,
    now_ms: i64,
) -> Result<(Vec<BaselineCheckResult>, Selected), String> {
    let mid = mission.ok_or(USAGE)?;
    let rows = store
        .ok_or(USAGE)?
        .feature_attestations_for_missions(&[mid], 128)
        .map_err(err)?;
    let (signer, key) = auth.map_or((None, None), |(s, k)| (Some(s), Some(k)));
    let trust = build_incremental_trust(signer, key, verifier)?;
    let (reused, to_run) =
        partition_incremental(&rows, selected, input_digests, &trust, verifier, now_ms);
    eprintln!(
        "incremental: reused={} executed={}",
        reused.len(),
        to_run.len()
    );
    Ok((reused, to_run))
}

pub(crate) fn cmd_verify(args: &[String]) -> Result<i32, String> {
    let (mut flags, dry_run, incremental) = parse_verify_flags(args)?;
    let only = flags.remove("--only").unwrap_or_default();
    let flag = |name: &str| flags.get(name).and_then(|v| v.last().cloned());
    let env = crate::config::env_value;
    let mission = flag("--mission").and_then(|m| m.parse::<i64>().ok());
    if incremental && mission.is_none() {
        return Err(format!("--incremental requires --mission\n{USAGE}"));
    }
    let repo = PathBuf::from(flag("--repo").unwrap_or_else(|| ".".into()));
    let wanted = format!("{}^{{commit}}", flag("--commit").ok_or(USAGE)?);
    let commit = git(&repo, &["rev-parse", "--verify", &wanted]).ok_or(wanted)?;
    let signer = flag("--signer").or_else(|| env("SPAWN_GATE_VERIFIER"));
    let key = flag("--key").or_else(|| env("SPAWN_GATE_SIGNING_KEY_FILE"));
    let signing = match (dry_run, mission, &signer, key) {
        (true, ..) => None,
        (false, Some(m), Some(_), Some(k)) => Some((m, load_signing_key(Path::new(&k))?)),
        _ => return Err(format!("--mission, --signer and --key sign\n{USAGE}")),
    };
    let store = match (mission, dry_run, incremental) {
        (Some(_), false, _) | (Some(_), _, true) => Some(crate::config::open_store()?),
        (Some(_), true, false) => crate::config::open_store().ok(),
        (None, ..) => None,
    };
    let mission_gate = || {
        let row = store.as_ref()?.mission_by_id(mission?).ok()??;
        Some(PathBuf::from(row["gate"].as_str()?)).filter(|g| g.is_dir())
    };
    let work = TempDirGuard::create("spawn-baseline")?;
    let tree = work.path.join("tree");
    export_tree(&repo, &commit, &tree)?;
    let gate = resolve_gate(flag("--gate"), &tree, mission_gate)?;
    let scenarios = gate.clone().unwrap_or_else(|| tree.join("rsi/scenarios"));
    let registry = std::fs::read(tree.join("docs/feature-map/registry.json")).map_err(err)?;
    let v_digest = verifier_digest(&tree, &scenarios)?;
    let input_digests = compute_input_digests(&tree, incremental)?;
    let selected = select(&registry, &only)?;
    let now_ms = crate::serve::now_ms();
    let (mut reused, to_run) = if incremental {
        let auth = signer.as_deref().zip(signing.as_ref().map(|(_, k)| k));
        resolve_incremental_runs(
            store.as_ref(),
            mission,
            auth,
            selected,
            &input_digests,
            v_digest,
            now_ms,
        )?
    } else {
        (Vec::new(), selected)
    };
    let fresh = run_checks(
        &repo,
        &commit,
        &work.path,
        gate.as_deref(),
        &to_run,
        &input_digests,
    )?;
    reused.extend(fresh);
    reused.sort_by(|a, b| a.id.cmp(&b.id));
    let statement = Statement {
        commit: spawn_core::id::CommitId::new(commit.clone()).map_err(err)?,
        registry_digest: Sha256::of(&registry),
        verifier_digest: v_digest,
        signer: spawn_core::coord::Text::new(signer.unwrap_or_else(|| "dry-run".into()))
            .map_err(err)?,
        issued_at_ms: Some(now_ms),
        results: reused,
    };
    let code = i32::from(statement.results.iter().any(|r| !r.passed));
    let Some((mission, key)) = signing else {
        println!("{}", serde_json::to_string(&statement).map_err(err)?);
        return Ok(code);
    };
    let store = store.ok_or(USAGE)?;
    let row = store
        .feature_attestation_get_for_signer(mission, &commit, statement.signer.as_str())
        .map_err(err)?
        .filter(|_| !only.is_empty());
    let statement = merge(&row.unwrap_or_default(), statement, &key.public_key().0)?;
    let text = String::from_utf8(statement.encode().map_err(err)?).map_err(err)?;
    let sig = key.sign_b64u(text.as_bytes());
    store
        .feature_attestation_upsert_for_signer(
            mission,
            &commit,
            statement.signer.as_str(),
            &text,
            &sig,
        )
        .map_err(err)?;
    println!("{text}");
    Ok(code)
}

#[cfg(test)]
mod tests;
