//! Native Rust `spawn evolve` subcommand:
//! - `spawn evolve verify-cairn --cand <file.ca> [--contract <spec.ca>] [--no-total-rules] [--json]`
//! - `spawn evolve run --spec <md> --seed <file> --eval-cmd <cmd> [options]`

mod adversary;
mod patrol;
#[cfg(test)]
mod tests;
mod worktree;

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::control::{
    EXPERIMENT_LEDGER_SCHEMA, ExperimentEntry, ExperimentLedger, ExperimentVerdict,
};
use spawn_core::evolve::{
    ArchiveInsert, CandidateSnapshot, CaseVerdict, EVOLVE_REPORT_SCHEMA, EvolveCandidate,
    EvolveOperator, IslandTopology, MetamorphicCheck, Ucb1Bandit, analyze_source,
    check_compress_gate, diff_case_verdicts, evolve_ledger_entry, extract_fenced_code,
    extract_hypothesis, format_case_diff, format_experiment_ledger, paired_bootstrap_gate,
    recommended_islands, score_metamorphic_invariance,
};

use crate::config::{env_value, home_dir, read_token_file};

pub(crate) const USAGE: &str = "usage: spawn evolve verify-cairn (--cand <file.ca> [--contract <spec.ca>] [--no-total-rules] | --all [--repo <dir>] [--concurrency <K>] [--require-total-rules]) [--json]\n       \
    spawn evolve audit-verifier --code <file> --eval-cmd <cmd> [--max-mutants <N>] [--min-kill-pct <P>] [--concurrency <K>] [--workspace <repo> --target <rel>] [--json]\n       \
    spawn evolve red-team --code <file> --spec <md> --vault <json> [--red-team-model <m>] [--judge-models <csv>] [--count <N>] [--exclude-cases <csv>] [--api-url <url>] [--json]\n       \
    spawn evolve patrol [--repo <dir>] [--state-dir <dir>] [--red-team-count <N>] [--red-team-every-hours <H>] [--skip-red-team] [--api-url <url>] [--json]\n       \
    spawn evolve run --spec <md> --seed <file> --eval-cmd <cmd> [--holdout-cmd <cmd>] [--budget <N>] [--islands <auto|N>] [--concurrency <K>] [--models <csv>] [--think <disabled|strategic|all>] [--red-team-models <csv>] [--judge-models <csv>] [--adversarial-vault <json>] [--red-team-every <R>] [--exclude-cases <csv>] [--workspace <repo> --target <rel>] [--state <json>] [--api-url <url>] [--out <json>]";

pub(super) const DEFAULT_API_URL: &str =
    "https://ark.cn-beijing.volces.com/api/v3/chat/completions";
const SYS_PROMPT: &str = "You are Spawn's native evolutionary compiler. Maximize primary, tail, \
    and metamorphic robustness while keeping code concise and low-coupling. Output a 1-line \
    `Hypothesis: ...` followed by a single fenced code block containing the complete updated implementation.";

static LLM_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThinkingMode {
    Disabled {},
    Strategic {},
    All {},
}

impl ThinkingMode {
    fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("disabled" | "off" | "none") => Self::Disabled {},
            Some("all" | "always") => Self::All {},
            _ => Self::Strategic {},
        }
    }
    fn enabled_for(self, op: EvolveOperator) -> bool {
        match self {
            Self::Disabled {} => false,
            Self::All {} => true,
            Self::Strategic {} => !matches!(op, EvolveOperator::ReflectMutate {}),
        }
    }
}

pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    match args.split_first() {
        Some((v, rest)) if v == "verify-cairn" => verify_cairn_cmd(rest),
        Some((v, rest)) if v == "audit-verifier" => adversary::audit_verifier_cmd(rest),
        Some((v, rest)) if v == "red-team" => adversary::red_team_cmd(rest),
        Some((v, rest)) if v == "patrol" => patrol::patrol_cmd(rest),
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

pub(super) fn flag(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find_map(|w| (w[0] == name).then(|| w[1].clone()))
}

pub(super) fn read_flag_file(args: &[String], name: &str) -> Result<String, String> {
    let p = flag(args, name).ok_or_else(|| format!("missing {name} <path>"))?;
    fs::read_to_string(&p).map_err(|e| format!("read {p}: {e}"))
}

pub(super) fn run_cmd_stdin(cmd: &mut Command, input: &[u8]) -> std::io::Result<Output> {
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

pub(super) struct CairnVerifyResult {
    pub(super) kernel: String,
    pub(super) rc: i32,
    pub(super) stage: &'static str,
    pub(super) inductive: Option<bool>,
    pub(super) build_ms: f64,
    pub(super) diag: String,
}

impl CairnVerifyResult {
    pub(super) const fn ok(&self) -> bool {
        self.rc == 0 && matches!(self.stage.as_bytes(), b"ok")
    }
    pub(super) fn to_json(&self) -> Value {
        json!({
            "kernel": self.kernel, "ok": self.ok(), "rc": self.rc, "stage": self.stage,
            "proof_ok": self.ok(), "inductive": self.inductive,
            "build_ms": self.build_ms, "diag": self.diag,
        })
    }
}

pub(super) fn verify_single_cairn(
    cand: &Path,
    contract: Option<&str>,
    total_rules: bool,
) -> Result<CairnVerifyResult, String> {
    let cairnc = env_value("SPAWN_CAIRNC").unwrap_or_else(|| "cairnc".into());
    let seq = LLM_SEQ.fetch_add(1, Ordering::Relaxed);
    let work = std::env::temp_dir().join(format!(
        "spawn-evolve-cairn-{}-{}-{seq}",
        std::process::id(),
        spawn_core::server_error::now_ms()
    ));
    let out_dir = work.join("out");
    fs::create_dir_all(&out_dir).map_err(|e| format!("mkdir {}: {e}", out_dir.display()))?;
    let out_s = out_dir.to_string_lossy().into_owned();
    let cand_s = cand.to_string_lossy().into_owned();
    let t0 = Instant::now();
    let mut cmd = Command::new(&cairnc);
    cmd.args(["build", &cand_s, "--out", &out_s])
        .args(["--emit-rust", "--fast", "--json"]);
    if let Some(spec) = contract {
        cmd.args(["--contract", spec]);
    }
    if total_rules {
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
    let root = cand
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
    let stage = if rc == 0 && proof_ok {
        "ok"
    } else if rc == 3 {
        "check"
    } else {
        "verify"
    };
    let kernel = cand
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();
    Ok(CairnVerifyResult {
        kernel,
        rc,
        stage,
        inductive,
        build_ms,
        diag,
    })
}

pub(super) fn verify_cairn_fleet(
    repo: &Path,
    total_rules: bool,
    conc: usize,
) -> Result<Value, String> {
    let dir = repo.join("spec/cairn");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| format!("read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "ca"))
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!("no .ca kernels found under {}", dir.display()));
    }
    let t0 = Instant::now();
    let mut results: Vec<CairnVerifyResult> = Vec::with_capacity(files.len());
    for chunk in files.chunks(conc.clamp(1, 8)) {
        let batch: Vec<Result<CairnVerifyResult, String>> = std::thread::scope(|s| {
            let hs: Vec<_> = chunk
                .iter()
                .map(|p| s.spawn(|| verify_single_cairn(p, None, total_rules)))
                .collect();
            hs.into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err("verify thread panic".into()))
                })
                .collect()
        });
        for item in batch {
            results.push(item?);
        }
    }
    let elapsed_ms = (t0.elapsed().as_secs_f64() * 100_000.0).round() / 100.0;
    let passed = results.iter().filter(|r| r.ok()).count();
    let inductive = results.iter().filter(|r| r.inductive == Some(true)).count();
    let failed: Vec<String> = results
        .iter()
        .filter(|r| !r.ok())
        .map(|r| r.kernel.clone())
        .collect();
    let kernels: Vec<Value> = results
        .iter()
        .map(|r| {
            json!({"kernel": r.kernel, "ok": r.ok(), "stage": r.stage, "inductive": r.inductive, "build_ms": r.build_ms})
        })
        .collect();
    Ok(json!({
        "ok": failed.is_empty(), "total": results.len(), "passed": passed,
        "inductive": inductive, "failed": failed, "elapsed_ms": elapsed_ms, "kernels": kernels,
    }))
}

fn verify_cairn_cmd(args: &[String]) -> Result<i32, String> {
    let as_json = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| a == "--all") {
        let total_rules = args.iter().any(|a| a == "--require-total-rules");
        let repo = flag(args, "--repo").map_or_else(|| PathBuf::from("."), PathBuf::from);
        let conc = flag(args, "--concurrency")
            .and_then(|s| s.parse().ok())
            .unwrap_or(4);
        let rep = verify_cairn_fleet(&repo, total_rules, conc)?;
        let ok = rep["ok"].as_bool().unwrap_or(false);
        if as_json {
            println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
        } else {
            println!(
                "verify-cairn --all: ok={ok} passed={}/{} inductive={} elapsed_ms={}",
                rep["passed"], rep["total"], rep["inductive"], rep["elapsed_ms"]
            );
        }
        return Ok(i32::from(!ok));
    }
    let total_rules = !args.iter().any(|a| a == "--no-total-rules");
    let cand = flag(args, "--cand").ok_or("missing --cand <file.ca> (or --all)")?;
    let res = verify_single_cairn(
        Path::new(&cand),
        flag(args, "--contract").as_deref(),
        total_rules,
    )?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&res.to_json()).unwrap_or_default()
        );
    } else {
        println!(
            "verify-cairn: ok={} stage={} rc={} inductive={:?} build_ms={:.1}",
            res.ok(),
            res.stage,
            res.rc,
            res.inductive,
            res.build_ms
        );
    }
    Ok(i32::from(!res.ok()))
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct EvalOutput {
    pub(super) ok: bool,
    pub(super) primary: f64,
    pub(super) tail: f64,
    pub(super) latency_ms: f64,
    #[serde(skip_serializing)]
    pub(super) diag_rich: Option<String>,
    #[serde(skip_serializing)]
    pub(super) diag: Option<String>,
    #[serde(skip_serializing)]
    pub(super) case_verdicts: Vec<CaseVerdict>,
    #[serde(skip_serializing)]
    pub(super) metamorphic_checks: Vec<MetamorphicCheck>,
    pub(super) error: Option<String>,
}

#[derive(Clone)]
pub(super) struct EvalTarget {
    pub(super) eval_cmd: String,
    pub(super) workspace: Option<PathBuf>,
    pub(super) target_rel: Option<String>,
    pub(super) worktree_root: PathBuf,
    pub(super) vault_path: Option<PathBuf>,
}

pub(super) fn run_eval(target: &EvalTarget, code: &str, split: &str) -> EvalOutput {
    let t0 = Instant::now();
    let wt = match &target.workspace {
        Some(repo) => {
            let files = match worktree::parse_candidate_files(code, target.target_rel.as_deref()) {
                Ok(f) => f,
                Err(e) => {
                    return EvalOutput {
                        error: Some(e),
                        ..Default::default()
                    };
                }
            };
            match worktree::DisposableWorktree::create(repo, &target.worktree_root, &files) {
                Ok(w) => Some(w),
                Err(e) => {
                    return EvalOutput {
                        error: Some(e),
                        ..Default::default()
                    };
                }
            }
        }
        None => None,
    };
    let mut cmd = Command::new("sh");
    cmd.args(["-c", &target.eval_cmd])
        .env("SPAWN_EVOLVE_SPLIT", split);
    if let Some(ref vp) = target.vault_path {
        cmd.env("SPAWN_EVOLVE_VAULT", vp);
    }
    if let Some(ref w) = wt {
        cmd.current_dir(w.path());
    }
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

fn call_llm_once(
    api_url: &str,
    model: &str,
    sys: &str,
    user: &str,
    thinking: bool,
) -> Result<String, String> {
    let key = match env_value("SPAWN_EVOLVE_API_KEY").filter(|s| !s.trim().is_empty()) {
        Some(v) => zeroize::Zeroizing::new(v.trim().to_string()),
        None => read_token_file(
            "SPAWN_EVOLVE_API_KEY",
            &home_dir()
                .ok_or("HOME not set")?
                .join(".config/ark-media/api_key"),
        )?,
    };
    let (max_tok, timeout, think_ty) = if thinking {
        (16384, 240, "enabled")
    } else {
        (4096, 90, "disabled")
    };
    let body = serde_json::to_vec(&json!({
        "model": model, "max_tokens": max_tok, "thinking": {"type": think_ty},
        "messages": [{"role": "system", "content": sys}, {"role": "user", "content": user}],
    }))
    .map_err(|e| format!("encode request: {e}"))?;
    let seq = LLM_SEQ.fetch_add(1, Ordering::Relaxed);
    let hdr = std::env::temp_dir().join(format!(
        "spawn-evolve-hdr-{}-{}-{seq}.cfg",
        std::process::id(),
        spawn_core::server_error::now_ms()
    ));
    let cfg = format!(
        "request = \"POST\"\nmax-time = {timeout}\nheader = \"Content-Type: application/json\"\nheader = \"Authorization: Bearer {}\"\n",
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

pub(super) fn call_llm(
    api_url: &str,
    model: &str,
    sys: &str,
    user: &str,
    thinking: bool,
) -> Result<String, String> {
    match call_llm_once(api_url, model, sys, user, thinking) {
        Ok(s) => Ok(s),
        Err(_) if thinking => call_llm_once(api_url, model, sys, user, false),
        Err(e) => Err(e),
    }
}

fn fmt_parent(label: &str, c: &EvolveCandidate) -> String {
    format!(
        "{label} (c{}, primary={:.2}, tail={:.2}, loc={}):\n```\n{}\n```",
        c.cid, c.primary, c.tail, c.loc, c.code
    )
}

struct PlannedTask {
    cid: u32,
    island_id: usize,
    op: EvolveOperator,
    model: String,
    thinking: bool,
    parent: EvolveCandidate,
    parent_ids: Vec<u32>,
    prompt: String,
}

fn plan_island_task(
    spec: &str,
    cid: u32,
    island_id: usize,
    wave: u32,
    cfg: &RunConfig,
    st: &RunState,
) -> Option<PlannedTask> {
    let (parent, mate) = st.topology.select_parents(island_id, wave)?;
    let niche = st.topology.islands()[island_id % st.topology.islands().len()].niche;
    let model = st.bandit.select()?.to_string();
    let led = format_experiment_ledger(&st.entries, 8);
    let p_str = fmt_parent("Parent", &parent);
    let mut parent_ids = vec![parent.cid];
    let (op, hdr, body) = if wave > 0
        && cfg.compress_every > 0
        && wave.is_multiple_of(cfg.compress_every)
        && parent.loc > 40
        && parent.cid != 0
    {
        (
            EvolveOperator::CompressHistory {},
            format!(
                "COMPRESS HISTORY (island={} niche={} loc <= {}, simplicity >= {:.1})",
                island_id,
                niche.label(),
                parent.loc,
                parent.simplicity
            ),
            format!("{p_str}\n\nDiagnostics:\n{}", parent.diag_summary),
        )
    } else if wave.is_multiple_of(2)
        && let Some(m) = mate
    {
        parent_ids.push(m.cid);
        (
            EvolveOperator::Crossover {},
            format!(
                "CROSSOVER (island={} niche={}: synthesize two diverse MAP-Elites parents)",
                island_id,
                niche.label()
            ),
            format!(
                "{}\n\n{}\n\nParent A Diagnostics:\n{}",
                fmt_parent("Parent A", &parent),
                fmt_parent("Parent B", &m),
                parent.diag_summary
            ),
        )
    } else {
        (
            EvolveOperator::ReflectMutate {},
            format!(
                "COUNTEREXAMPLE-GUIDED MUTATION (island={} niche={})",
                island_id,
                niche.label()
            ),
            format!("{p_str}\n\nDiagnostics:\n{}", parent.diag_summary),
        )
    };
    let thinking = cfg.thinking.enabled_for(op);
    let prompt = format!("{spec}\n\nOPERATION: {hdr}.\n\n{body}\n\nLedger:\n{led}");
    Some(PlannedTask {
        cid,
        island_id,
        op,
        model,
        thinking,
        parent,
        parent_ids,
        prompt,
    })
}

fn enrich_diag(ev: &EvalOutput, parent_verdicts: &[CaseVerdict]) -> String {
    let mut parts = Vec::new();
    if !ev.case_verdicts.is_empty() && !parent_verdicts.is_empty() {
        let diff = diff_case_verdicts(parent_verdicts, &ev.case_verdicts);
        parts.push(format!(
            "Counterfactual diff vs parent:\n{}",
            format_case_diff(&diff, 8)
        ));
    }
    if !ev.metamorphic_checks.is_empty() {
        let m = score_metamorphic_invariance(&ev.metamorphic_checks);
        parts.push(format!(
            "Metamorphic stability: {:.1}% ({}/{}) flips={:?}",
            m.stability_pct,
            m.invariant_pairs,
            m.total_pairs,
            &m.flipped_ids[..m.flipped_ids.len().min(6)]
        ));
    }
    if let Some(d) = ev.diag_rich.as_deref().or(ev.diag.as_deref())
        && !d.trim().is_empty()
    {
        parts.push(d.to_string());
    }
    parts.join("\n\n")
}

fn mk_cand(
    meta: (u32, EvolveOperator, String, Vec<u32>),
    code: String,
    ev: &EvalOutput,
    diag: String,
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
        diag_summary: diag,
        hypothesis,
        shingles: m.shingles,
    }
}

struct RunConfig {
    spec: String,
    api_url: String,
    target: EvalTarget,
    budget: u32,
    islands: usize,
    concurrency: usize,
    migrate_every: u32,
    compress_every: u32,
    thinking: ThinkingMode,
    state_path: Option<PathBuf>,
    red_team_models: Vec<String>,
    judge_models: Vec<String>,
    red_team_every: u32,
    red_team_count: usize,
    exclude_csv: Option<String>,
}

struct RunState {
    topology: IslandTopology,
    bandit: Ucb1Bandit,
    entries: Vec<ExperimentEntry>,
    seed_code: String,
    wave: u32,
    next_cid: u32,
}

#[derive(Serialize, Deserialize)]
struct EvolveCheckpoint {
    wave: u32,
    next_cid: u32,
    islands: Vec<(usize, Vec<CandidateSnapshot>)>,
    entries: Vec<ExperimentEntry>,
}

fn save_checkpoint(path: &Path, st: &RunState) {
    let ck = EvolveCheckpoint {
        wave: st.wave,
        next_cid: st.next_cid,
        islands: st.topology.snapshot(),
        entries: st.entries.clone(),
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&ck) {
        let _ = fs::write(path, bytes);
    }
}

enum TaskOutcome {
    LlmFailed {},
    PreRejected {
        reason: String,
        hyp: String,
        reward: f64,
    },
    Evaluated {
        code: String,
        hyp: String,
        ev: EvalOutput,
    },
}

fn execute_planned(task: &PlannedTask, cfg: &RunConfig) -> TaskOutcome {
    let Ok(raw) = call_llm(
        &cfg.api_url,
        &task.model,
        SYS_PROMPT,
        &task.prompt,
        task.thinking,
    ) else {
        return TaskOutcome::LlmFailed {};
    };
    let (code, hyp) = (extract_fenced_code(&raw), extract_hypothesis(&raw));
    let m = analyze_source(&code);
    if matches!(task.op, EvolveOperator::CompressHistory {})
        && let Err(reason) = check_compress_gate(&task.parent, m.loc, m.simplicity)
    {
        return TaskOutcome::PreRejected {
            reason,
            hyp,
            reward: -0.05,
        };
    }
    TaskOutcome::Evaluated {
        ev: run_eval(&cfg.target, &code, "dev"),
        code,
        hyp,
    }
}

fn push_discard(
    st: &mut RunState,
    model: &str,
    reward: f64,
    cid: u32,
    hyp: String,
    reason: String,
) {
    st.bandit.update(model, reward);
    st.entries.push(evolve_ledger_entry(
        cid,
        hyp,
        None,
        ExperimentVerdict::Discard { reason },
    ));
}

fn integrate_outcome(task: PlannedTask, out: TaskOutcome, st: &mut RunState) {
    let (prev_p, prev_t) = st
        .topology
        .global_champion()
        .map_or((0.0, 0.0), |c| (c.primary, c.tail));
    match out {
        TaskOutcome::LlmFailed {} => st.bandit.update(&task.model, -0.2),
        TaskOutcome::PreRejected {
            reason,
            hyp,
            reward,
        } => {
            push_discard(st, &task.model, reward, task.cid, hyp, reason);
        }
        TaskOutcome::Evaluated { code, hyp, ev } => {
            if st
                .topology
                .is_global_duplicate(&analyze_source(&code).shingles, 0.96)
            {
                return push_discard(
                    st,
                    &task.model,
                    0.0,
                    task.cid,
                    hyp,
                    "novelty_duplicate".into(),
                );
            }
            if !ev.ok {
                return push_discard(
                    st,
                    &task.model,
                    -0.15,
                    task.cid,
                    hyp,
                    ev.error.unwrap_or_else(|| "eval_failed".into()),
                );
            }
            let p_verdicts = st.topology.verdicts_of(task.parent.cid).to_vec();
            let diag = enrich_diag(&ev, &p_verdicts);
            let (ep, et, verdicts) = (ev.primary, ev.tail, ev.case_verdicts.clone());
            let cand = mk_cand(
                (task.cid, task.op, task.model.clone(), task.parent_ids),
                code,
                &ev,
                diag,
                hyp.clone(),
            );
            let metric = format!(
                "isl={} primary={:.2} tail={:.2} loc={}",
                task.island_id, cand.primary, cand.tail, cand.loc
            );
            let (reward, outcome) = match st.topology.insert(task.island_id, cand, verdicts) {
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
            st.bandit.update(&task.model, reward);
            st.entries
                .push(evolve_ledger_entry(task.cid, hyp, Some(metric), outcome));
        }
    }
}

fn parse_run_config(args: &[String]) -> Result<(RunConfig, String, Vec<String>), String> {
    let (spec, seed) = (
        read_flag_file(args, "--spec")?,
        read_flag_file(args, "--seed")?,
    );
    let eval_cmd = flag(args, "--eval-cmd").ok_or("missing --eval-cmd <cmd>")?;
    let parse_u = |k: &str, d: u32| flag(args, k).and_then(|s| s.parse().ok()).unwrap_or(d);
    let budget = parse_u("--budget", 6);
    let req_islands = flag(args, "--islands")
        .filter(|s| !s.eq_ignore_ascii_case("auto"))
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let islands = recommended_islands(budget, req_islands);
    let concurrency = (parse_u("--concurrency", 3) as usize).clamp(1, 8);
    let csv = |k: &str| -> Vec<String> {
        flag(args, k)
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let models = {
        let v = csv("--models");
        if v.is_empty() {
            vec!["deepseek-v4-1-flash-261214".into()]
        } else {
            v
        }
    };
    let red_team_models = csv("--red-team-models");
    let judge_models = {
        let v = csv("--judge-models");
        if v.is_empty() {
            vec![
                "deepseek-v4-1-flash-261214".into(),
                "kimi-k3-2-flash-261221".into(),
            ]
        } else {
            v
        }
    };
    let cfg = RunConfig {
        spec,
        api_url: flag(args, "--api-url").unwrap_or_else(|| DEFAULT_API_URL.into()),
        target: EvalTarget {
            eval_cmd,
            workspace: flag(args, "--workspace").map(PathBuf::from),
            target_rel: flag(args, "--target"),
            worktree_root: flag(args, "--worktree-root").map_or_else(
                || std::env::temp_dir().join("spawn-evolve-wt"),
                PathBuf::from,
            ),
            vault_path: flag(args, "--adversarial-vault").map(PathBuf::from),
        },
        budget,
        islands,
        concurrency,
        migrate_every: parse_u("--migrate-every", 2),
        compress_every: parse_u("--compress-every", 3),
        thinking: ThinkingMode::parse(flag(args, "--think").as_deref()),
        state_path: flag(args, "--state").map(PathBuf::from),
        red_team_models,
        judge_models,
        red_team_every: parse_u("--red-team-every", 2),
        red_team_count: (parse_u("--red-team-count", 4) as usize).clamp(1, 12),
        exclude_csv: flag(args, "--exclude-cases"),
    };
    Ok((cfg, seed, models))
}

fn init_run_state(cfg: &RunConfig, seed: String, models: Vec<String>) -> Result<RunState, String> {
    if let Some(ref sp) = cfg.state_path
        && sp.is_file()
        && let Ok(raw) = fs::read(sp)
        && let Ok(ck) = serde_json::from_slice::<EvolveCheckpoint>(&raw)
    {
        return Ok(RunState {
            topology: IslandTopology::from_snapshot(cfg.islands, 8, ck.islands),
            bandit: Ucb1Bandit::new(models),
            entries: ck.entries,
            seed_code: seed,
            wave: ck.wave,
            next_cid: ck.next_cid,
        });
    }
    let sev = run_eval(&cfg.target, &seed, "dev");
    if !sev.ok {
        return Err(format!(
            "seed dev eval failed: {}",
            sev.error.unwrap_or_default()
        ));
    }
    let mut topology = IslandTopology::new(cfg.islands, 8);
    let diag = enrich_diag(&sev, &[]);
    let verdicts = sev.case_verdicts.clone();
    let cand = mk_cand(
        (0, EvolveOperator::Seed {}, "baseline".into(), Vec::new()),
        seed.clone(),
        &sev,
        diag,
        "baseline seed".into(),
    );
    topology.seed(&cand, verdicts);
    Ok(RunState {
        topology,
        bandit: Ucb1Bandit::new(models),
        entries: Vec::new(),
        seed_code: seed,
        wave: 0,
        next_cid: 1,
    })
}

pub(super) fn pick_cross_family_red_team<'a>(
    rt_models: &'a [String],
    champ_model: &str,
    round: usize,
) -> Option<&'a str> {
    if rt_models.is_empty() {
        return None;
    }
    let champ_fam = adversary::infer_family(champ_model);
    let mut ordered: Vec<&str> = rt_models
        .iter()
        .filter(|m| adversary::infer_family(m) != champ_fam)
        .map(String::as_str)
        .collect();
    for m in rt_models {
        if adversary::infer_family(m) == champ_fam {
            ordered.push(m.as_str());
        }
    }
    Some(ordered[round % ordered.len()])
}

fn rescore_topology_on_vault(cfg: &RunConfig, st: &mut RunState) {
    let snaps = st.topology.snapshot();
    let mut unique: std::collections::BTreeMap<u32, CandidateSnapshot> =
        std::collections::BTreeMap::new();
    for (_, items) in &snaps {
        for s in items {
            unique.entry(s.candidate.cid).or_insert_with(|| s.clone());
        }
    }
    let items: Vec<CandidateSnapshot> = unique.into_values().collect();
    let rescored: std::collections::BTreeMap<u32, (EvalOutput, String)> = std::thread::scope(|s| {
        let hs: Vec<_> = items
            .iter()
            .map(|snap| {
                s.spawn(|| {
                    let ev = run_eval(&cfg.target, &snap.code, "dev");
                    let diag = enrich_diag(&ev, &snap.case_verdicts);
                    (snap.candidate.cid, ev, diag)
                })
            })
            .collect();
        hs.into_iter()
            .filter_map(|h| h.join().ok())
            .filter(|(_, ev, _)| ev.ok)
            .map(|(cid, ev, diag)| (cid, (ev, diag)))
            .collect()
    });
    let mut fresh = IslandTopology::new(cfg.islands, 8);
    for (isl_id, list) in snaps {
        for snap in list {
            let (mut cand, mut verdicts) = snap.into_candidate();
            if let Some((ev, diag)) = rescored.get(&cand.cid) {
                cand.primary = ev.primary;
                cand.tail = ev.tail;
                cand.diag_summary.clone_from(diag);
                verdicts.clone_from(&ev.case_verdicts);
            }
            fresh.insert(isl_id, cand, verdicts);
        }
    }
    st.topology = fresh;
}

fn maybe_run_red_team(
    cfg: &RunConfig,
    st: &mut RunState,
    rt_log: &mut Vec<adversary::RedTeamSummary>,
) {
    if cfg.red_team_models.is_empty()
        || cfg.red_team_every == 0
        || st.next_cid > cfg.budget
        || !st.wave.is_multiple_of(cfg.red_team_every)
    {
        return;
    }
    let Some(ref vp) = cfg.target.vault_path else {
        return;
    };
    let Some(champ) = st.topology.global_champion().cloned() else {
        return;
    };
    let Some(rt_model) =
        pick_cross_family_red_team(&cfg.red_team_models, &champ.model, rt_log.len())
    else {
        return;
    };
    let rt_cfg = adversary::RedTeamCfg {
        api_url: &cfg.api_url,
        red_team_model: rt_model,
        judge_models: &cfg.judge_models,
        rubric: &cfg.spec,
        vault_path: vp,
        exclude_csv: cfg.exclude_csv.as_deref(),
        count: cfg.red_team_count,
    };
    if let Ok(sum) = adversary::run_red_team_round(&champ.code, &rt_cfg) {
        if sum.admitted > 0 {
            rescore_topology_on_vault(cfg, st);
        }
        rt_log.push(sum);
    }
}

fn run_evolve_cmd(args: &[String]) -> Result<i32, String> {
    let (cfg, seed, models) = parse_run_config(args)?;
    let mut st = init_run_state(&cfg, seed, models)?;
    let mut rt_log: Vec<adversary::RedTeamSummary> = Vec::new();
    while st.next_cid <= cfg.budget {
        st.wave += 1;
        let rem = (cfg.budget - st.next_cid + 1) as usize;
        let batch_n = cfg.concurrency.min(rem);
        let mut tasks = Vec::with_capacity(batch_n);
        for slot in 0..batch_n {
            let isl = ((st.wave as usize).saturating_sub(1) * batch_n + slot) % cfg.islands;
            if let Some(t) = plan_island_task(&cfg.spec, st.next_cid, isl, st.wave, &cfg, &st) {
                st.next_cid += 1;
                tasks.push(t);
            }
        }
        let outcomes: Vec<TaskOutcome> = std::thread::scope(|s| {
            let handles: Vec<_> = tasks
                .iter()
                .map(|t| s.spawn(|| execute_planned(t, &cfg)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or(TaskOutcome::LlmFailed {}))
                .collect()
        });
        for (task, out) in tasks.into_iter().zip(outcomes) {
            integrate_outcome(task, out, &mut st);
        }
        if cfg.migrate_every > 0 && st.wave.is_multiple_of(cfg.migrate_every) {
            let _ = st.topology.migrate_ring();
        }
        maybe_run_red_team(&cfg, &mut st, &mut rt_log);
        if let Some(ref sp) = cfg.state_path {
            save_checkpoint(sp, &st);
        }
    }
    let champ = st
        .topology
        .global_champion()
        .ok_or("empty archive")?
        .clone();
    let (holdout, bootstrap) = match flag(args, "--holdout-cmd") {
        Some(hc) => {
            let ht = EvalTarget {
                eval_cmd: hc,
                ..cfg.target.clone()
            };
            let base_h = run_eval(&ht, &st.seed_code, "holdout");
            let champ_h = run_eval(&ht, &champ.code, "holdout");
            let bs = if !base_h.case_verdicts.is_empty()
                && base_h.case_verdicts.len() == champ_h.case_verdicts.len()
            {
                let b: Vec<f64> = base_h.case_verdicts.iter().map(|v| v.score).collect();
                let c: Vec<f64> = champ_h.case_verdicts.iter().map(|v| v.score).collect();
                Some(paired_bootstrap_gate(&b, &c, 2000, 42))
            } else {
                None
            };
            (Some(champ_h), bs)
        }
        None => (None, None),
    };
    let frontier: Vec<&EvolveCandidate> = st
        .topology
        .islands()
        .iter()
        .flat_map(|i| i.archive.elites())
        .collect();
    let text = serde_json::to_string_pretty(&json!({
        "schema": EVOLVE_REPORT_SCHEMA, "champion": champ, "champion_code": champ.code,
        "holdout": holdout, "holdout_bootstrap": bootstrap, "pareto_frontier": frontier,
        "islands": cfg.islands, "occupied_cells": st.topology.occupied_cells(),
        "migrations": st.topology.migrations(), "red_team_rounds": rt_log, "bandit": st.bandit.stats(),
        "experiment_ledger": ExperimentLedger { schema: EXPERIMENT_LEDGER_SCHEMA.into(), mission_id: 0, focus_objective: None, entries: st.entries },
    }))
    .map_err(|e| e.to_string())?;
    match flag(args, "--out") {
        Some(p) => fs::write(&p, format!("{text}\n")).map_err(|e| format!("write {p}: {e}"))?,
        None => println!("{text}"),
    }
    Ok(0)
}
