//! Native Rust `spawn evolve` subcommand:
//! - `spawn evolve verify-cairn --cand <file.ca> [--contract <spec.ca>] [--no-total-rules] [--json]`
//! - `spawn evolve run --spec <md> --seed <file> --eval-cmd <cmd> [--holdout-cmd <cmd>] ...`

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::control::{
    EXPERIMENT_LEDGER_SCHEMA, ExperimentEntry, ExperimentLedger, ExperimentVerdict,
};
use spawn_core::evolve::{
    ArchiveInsert, EVOLVE_REPORT_SCHEMA, EvolveCandidate, EvolveOperator, ParetoArchive,
    Ucb1Bandit, analyze_source, check_compress_gate, evolve_ledger_entry, extract_fenced_code,
    extract_hypothesis, format_experiment_ledger,
};

use crate::config::{env_value, home_dir, read_token_file};

pub(crate) const USAGE: &str = "usage: spawn evolve verify-cairn --cand <file.ca> [--contract <spec.ca>] [--no-total-rules] [--json]\n       \
    spawn evolve run --spec <md> --seed <file> --eval-cmd <cmd> [--holdout-cmd <cmd>] [--budget <N>] [--models <csv>] [--api-url <url>] [--out <json>]";

const DEFAULT_API_URL: &str = "https://ark.cn-beijing.volces.com/api/v3/chat/completions";
const SYS_PROMPT: &str = "You are Spawn's native evolutionary compiler. Maximize primary and tail scores \
    while keeping code concise and low-coupling. Output a 1-line `Hypothesis: ...` followed by a single \
    fenced code block containing the complete updated implementation.";

pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    match args.split_first() {
        Some((v, rest)) if v == "verify-cairn" => verify_cairn_cmd(rest),
        Some((v, rest)) if v == "run" => run_evolve_cmd(rest),
        Some((v, _)) if matches!(v.as_str(), "-h" | "--help") => {
            println!("{USAGE}");
            Ok(0)
        }
        _ => {
            eprintln!("{USAGE}");
            Ok(2)
        }
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find_map(|w| (w[0] == name).then(|| w[1].clone()))
}

fn read_flag_file(args: &[String], name: &str) -> Result<String, String> {
    let p = flag(args, name).ok_or_else(|| format!("missing {name} <path>"))?;
    fs::read_to_string(&p).map_err(|e| format!("read {p}: {e}"))
}

fn run_cmd_stdin(cmd: &mut Command, input: &[u8]) -> std::io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    child.wait_with_output()
}

fn verify_cairn_cmd(args: &[String]) -> Result<i32, String> {
    let cand = flag(args, "--cand").ok_or("missing --cand <file.ca>")?;
    let contract = flag(args, "--contract");
    let cairnc = env_value("SPAWN_CAIRNC").unwrap_or_else(|| "cairnc".into());
    let work = std::env::temp_dir().join(format!(
        "spawn-evolve-cairn-{}-{}",
        std::process::id(),
        spawn_core::server_error::now_ms()
    ));
    let out_dir = work.join("out");
    fs::create_dir_all(&out_dir).map_err(|e| format!("mkdir {}: {e}", out_dir.display()))?;
    let out_s = out_dir.to_string_lossy().into_owned();
    let t0 = Instant::now();
    let mut cmd = Command::new(&cairnc);
    cmd.args(["build", &cand, "--out", &out_s])
        .args(["--emit-rust", "--fast", "--json"]);
    if let Some(ref spec) = contract {
        cmd.args(["--contract", spec]);
    }
    if !args.iter().any(|a| a == "--no-total-rules") {
        cmd.arg("--require-total-rules");
    }
    let build = cmd.output().map_err(|e| format!("exec {cairnc}: {e}"))?;
    let build_ms = (t0.elapsed().as_secs_f64() * 100_000.0).round() / 100.0;
    let rc = build.status.code().unwrap_or(1);
    let raw = if build.stdout.is_empty() {
        &build.stderr
    } else {
        &build.stdout
    };
    let diag: String = String::from_utf8_lossy(raw)
        .trim()
        .chars()
        .take(3200)
        .collect();
    let proof_path = out_dir.join("cairn.proof.json");
    let root = Path::new(&cand)
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let (proof_ok, inductive) = if rc == 0 && proof_path.is_file() {
        let vp = Command::new(&cairnc)
            .args(["proof", "verify"])
            .arg(&proof_path)
            .args(["--out", &out_s, "--source-root"])
            .arg(&root)
            .arg("--json")
            .output()
            .ok();
        let ind = fs::read_to_string(&proof_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["protocols"][0]["inductive"].as_bool());
        (vp.is_some_and(|o| o.status.success()), ind)
    } else {
        (false, None)
    };
    let _ = fs::remove_dir_all(&work);
    let (ok, stage) = (
        rc == 0 && proof_ok,
        if rc == 0 && proof_ok {
            "ok"
        } else if rc == 3 {
            "check"
        } else {
            "verify"
        },
    );
    if args.iter().any(|a| a == "--json") {
        let j = json!({"ok": ok, "rc": rc, "stage": stage, "proof_ok": proof_ok, "inductive": inductive, "build_ms": build_ms, "diag": diag});
        println!("{}", serde_json::to_string_pretty(&j).unwrap_or_default());
    } else {
        println!(
            "verify-cairn: ok={ok} stage={stage} rc={rc} inductive={inductive:?} build_ms={build_ms:.1}"
        );
    }
    Ok(i32::from(!ok))
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct EvalOutput {
    ok: bool,
    primary: f64,
    tail: f64,
    latency_ms: f64,
    #[serde(skip_serializing)]
    diag_rich: Option<String>,
    #[serde(skip_serializing)]
    diag: Option<String>,
    error: Option<String>,
}

fn run_eval_cmd(eval_cmd: &str, code: &str, split: &str) -> EvalOutput {
    let t0 = Instant::now();
    let mut cmd = Command::new("sh");
    cmd.args(["-c", eval_cmd]).env("SPAWN_EVOLVE_SPLIT", split);
    let Ok(out) = run_cmd_stdin(&mut cmd, code.as_bytes()) else {
        return EvalOutput {
            error: Some("eval-cmd failed".into()),
            ..Default::default()
        };
    };
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let Ok(mut ev) = serde_json::from_slice::<EvalOutput>(&out.stdout) else {
        let err = String::from_utf8_lossy(&out.stderr);
        return EvalOutput {
            latency_ms: ms,
            error: Some(format!(
                "bad JSON (rc={:?}): {}",
                out.status.code(),
                err.trim()
            )),
            ..Default::default()
        };
    };
    if ev.latency_ms <= 0.0 {
        ev.latency_ms = ms;
    }
    ev
}

fn call_mutator_llm(api_url: &str, model: &str, user: &str) -> Result<String, String> {
    let key = match env_value("SPAWN_EVOLVE_API_KEY").filter(|s| !s.trim().is_empty()) {
        Some(v) => zeroize::Zeroizing::new(v.trim().to_string()),
        None => read_token_file(
            "SPAWN_EVOLVE_API_KEY",
            &home_dir()
                .ok_or("HOME not set")?
                .join(".config/ark-media/api_key"),
        )?,
    };
    let body = serde_json::to_vec(&json!({
        "model": model, "max_tokens": 4096, "thinking": {"type": "disabled"},
        "messages": [{"role": "system", "content": SYS_PROMPT}, {"role": "user", "content": user}],
    }))
    .map_err(|e| format!("encode request: {e}"))?;
    let hdr = std::env::temp_dir().join(format!(
        "spawn-evolve-hdr-{}-{}.cfg",
        std::process::id(),
        spawn_core::server_error::now_ms()
    ));
    let cfg = format!(
        "request = \"POST\"\nmax-time = 90\nheader = \"Content-Type: application/json\"\nheader = \"Authorization: Bearer {}\"\n",
        key.as_str()
    );
    fs::write(&hdr, cfg).map_err(|e| format!("write header cfg: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&hdr, fs::Permissions::from_mode(0o600));
    }
    let hdr_s = hdr.to_string_lossy().into_owned();
    let mut req = Command::new("curl");
    req.args(["-sS", api_url, "-K", &hdr_s, "--data-binary", "@-"]);
    let res = run_cmd_stdin(&mut req, &body);
    let _ = fs::remove_file(&hdr);
    let out = res.map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "curl failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let doc: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("llm json: {e}"))?;
    doc["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "llm returned empty content".into())
}

fn fmt_parent(label: &str, c: &EvolveCandidate) -> String {
    format!(
        "{label} (c{}, primary={:.2}, tail={:.2}, loc={}):\n```\n{}\n```",
        c.cid, c.primary, c.tail, c.loc, c.code
    )
}

fn build_step_prompt(
    spec: &str,
    step: u32,
    budget: u32,
    st: &RunState,
) -> Option<(EvolveOperator, EvolveCandidate, Vec<u32>, String)> {
    let best = st.archive.best_primary()?.clone();
    let led = format_experiment_ledger(&st.entries, 8);
    let p_str = fmt_parent("Parent", &best);
    let mut parents = vec![best.cid];
    let (op, hdr, body) =
        if step == budget && best.loc > 40 && st.archive.elites().iter().any(|e| e.cid != 0) {
            let h = format!(
                "COMPRESS HISTORY (loc <= {}, simplicity >= {:.1})",
                best.loc, best.simplicity
            );
            (
                EvolveOperator::CompressHistory {},
                h,
                format!("{p_str}\n\nDiagnostics:\n{}", best.diag_summary),
            )
        } else if step.is_multiple_of(3)
            && let Some(tb) = st.archive.best_tail()
            && tb.cid != 0
            && best.cid != 0
            && tb.cid != best.cid
        {
            parents.push(tb.cid);
            (
                EvolveOperator::Crossover {},
                "CROSSOVER (combine two evolved Pareto elites)".into(),
                format!(
                    "{}\n\n{}",
                    fmt_parent("Parent A", &best),
                    fmt_parent("Parent B", tb)
                ),
            )
        } else {
            (
                EvolveOperator::ReflectMutate {},
                "COUNTEREXAMPLE-GUIDED MUTATION".into(),
                format!("{p_str}\n\nDiagnostics:\n{}", best.diag_summary),
            )
        };
    let prompt = format!("{spec}\n\nOPERATION: {hdr}.\n\n{body}\n\nLedger:\n{led}");
    Some((op, best, parents, prompt))
}

fn mk_cand(
    meta: (u32, EvolveOperator, String, Vec<u32>),
    code: String,
    ev: EvalOutput,
    hypothesis: String,
) -> EvolveCandidate {
    let m = analyze_source(&code);
    EvolveCandidate {
        cid: meta.0,
        operator: meta.1,
        model: meta.2,
        parent_ids: meta.3,
        code,
        loc: m.loc,
        simplicity: m.simplicity,
        primary: ev.primary,
        tail: ev.tail,
        diag_summary: ev.diag_rich.or(ev.diag).unwrap_or_default(),
        hypothesis,
        shingles: m.shingles,
    }
}

struct RunState {
    archive: ParetoArchive,
    bandit: Ucb1Bandit,
    entries: Vec<ExperimentEntry>,
}

fn run_evolve_step(step: u32, budget: u32, cfg: (&str, &str, &str), st: &mut RunState) {
    let (spec, eval_cmd, api_url) = cfg;
    let Some(model) = st.bandit.select().map(str::to_string) else {
        return;
    };
    let Some((op, parent, parent_ids, prompt)) = build_step_prompt(spec, step, budget, st) else {
        return;
    };
    let (prev_p, prev_t) = (
        st.archive.best_primary().map_or(0.0, |c| c.primary),
        st.archive.best_tail().map_or(0.0, |c| c.tail),
    );
    let Ok(raw) = call_mutator_llm(api_url, &model, &prompt) else {
        return st.bandit.update(&model, -0.2);
    };
    let (code, hyp) = (extract_fenced_code(&raw), extract_hypothesis(&raw));
    let m = analyze_source(&code);
    let mut reject = |reward: f64, reason: String| {
        st.bandit.update(&model, reward);
        st.entries.push(evolve_ledger_entry(
            step,
            hyp.clone(),
            None,
            ExperimentVerdict::Discard { reason },
        ));
    };
    if matches!(op, EvolveOperator::CompressHistory {})
        && let Err(reason) = check_compress_gate(&parent, m.loc, m.simplicity)
    {
        return reject(-0.05, reason);
    }
    if st.archive.is_duplicate(&m.shingles, 0.96) {
        return reject(0.0, "novelty_duplicate".into());
    }
    let ev = run_eval_cmd(eval_cmd, &code, "dev");
    if !ev.ok {
        return reject(-0.15, ev.error.unwrap_or_else(|| "eval_failed".into()));
    }
    let (ep, et) = (ev.primary, ev.tail);
    let cand = mk_cand((step, op, model.clone(), parent_ids), code, ev, hyp.clone());
    let metric = format!(
        "primary={:.2} tail={:.2} loc={}",
        cand.primary, cand.tail, cand.loc
    );
    let (reward, outcome) = match st.archive.insert(cand) {
        ArchiveInsert::Added {} => (
            f64::from(u8::from(ep > prev_p + 1e-6))
                + 0.5 * f64::from(u8::from(et > prev_t + 1e-6))
                + 0.3,
            ExperimentVerdict::Keep {},
        ),
        ArchiveInsert::Dominated { by_cid } => (
            0.0,
            ExperimentVerdict::Discard {
                reason: format!("dominated_by_c{by_cid}"),
            },
        ),
    };
    st.bandit.update(&model, reward);
    st.entries
        .push(evolve_ledger_entry(step, hyp, Some(metric), outcome));
}

fn run_evolve_cmd(args: &[String]) -> Result<i32, String> {
    let (spec, seed) = (
        read_flag_file(args, "--spec")?,
        read_flag_file(args, "--seed")?,
    );
    let eval_cmd = flag(args, "--eval-cmd").ok_or("missing --eval-cmd <cmd>")?;
    let api_url = flag(args, "--api-url").unwrap_or_else(|| DEFAULT_API_URL.into());
    let budget: u32 = flag(args, "--budget")
        .and_then(|s| s.parse().ok())
        .unwrap_or(6);
    let raw_m = flag(args, "--models").unwrap_or_else(|| "deepseek-v4-1-flash-261214".into());
    let models: Vec<String> = raw_m
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let sev = run_eval_cmd(&eval_cmd, &seed, "dev");
    if !sev.ok {
        return Err(format!(
            "seed dev eval failed: {}",
            sev.error.unwrap_or_default()
        ));
    }
    let mut st = RunState {
        archive: ParetoArchive::new(8),
        bandit: Ucb1Bandit::new(models),
        entries: Vec::new(),
    };
    st.archive.insert(mk_cand(
        (0, EvolveOperator::Seed {}, "baseline".into(), Vec::new()),
        seed,
        sev,
        "baseline seed".into(),
    ));
    for step in 1..=budget {
        run_evolve_step(step, budget, (&spec, &eval_cmd, &api_url), &mut st);
    }
    let champ = st.archive.best_primary().ok_or("empty archive")?;
    let holdout = flag(args, "--holdout-cmd").map(|c| run_eval_cmd(&c, &champ.code, "holdout"));
    let text = serde_json::to_string_pretty(&json!({
        "schema": EVOLVE_REPORT_SCHEMA, "champion": champ, "champion_code": champ.code,
        "holdout": holdout, "pareto_frontier": st.archive.elites(), "bandit": st.bandit.stats(),
        "experiment_ledger": ExperimentLedger { schema: EXPERIMENT_LEDGER_SCHEMA.into(), mission_id: 0, focus_objective: None, entries: st.entries },
    }))
    .map_err(|e| e.to_string())?;
    match flag(args, "--out") {
        Some(p) => fs::write(&p, format!("{text}\n")).map_err(|e| format!("write {p}: {e}"))?,
        None => println!("{text}"),
    }
    Ok(0)
}
