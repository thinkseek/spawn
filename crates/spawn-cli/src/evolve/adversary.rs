//! Cross-family white-box red-team co-evolution, anti-poisoning blind consensus,
//! and mutation-testing verifier auditing (`spawn evolve audit-verifier|red-team`).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::evolve::{
    ConsensusVerdict, JudgeVote, generate_code_mutants, normalize_case_key, resolve_consensus,
    summarize_mutation_audit,
};

use super::{DEFAULT_API_URL, EvalTarget, call_llm, flag, read_flag_file, run_eval};

const RED_TEAM_SYS: &str = "You are an adversarial white-box red-team auditor. Given a task rubric \
    and a candidate implementation's source code, find exact blind spots, brittle keyword/regex \
    shortcuts, false positives, and false negatives. Output ONLY a JSON array of objects: \
    [{\"prompt\":\"...\",\"metamorphic_variant\":\"...\",\"trap_type\":\"...\"}]. \
    Each `metamorphic_variant` MUST preserve the EXACT same ground-truth label as `prompt` \
    while rephrasing wording, punctuation, or language mix. No markdown prose outside JSON.";

const JUDGE_SYS: &str = "You are an independent blind grader. Classify the single task prompt \
    strictly according to the rubric below. Output ONLY strict JSON: \
    {\"difficulty\":\"l1|l2|l3\",\"urgency\":\"interactive|async\"} (or {\"label\":\"...\"} if \
    the rubric defines a single label). Never include markdown or explanation.";

/// Infer canonical model family from a model identifier (e.g. `deepseek-v4-1-flash` -> `deepseek`).
pub(super) fn infer_family(model: &str) -> String {
    let base = model.rsplit('/').next().unwrap_or(model).trim();
    base.split(['-', '_', '.'])
        .next()
        .unwrap_or(base)
        .to_ascii_lowercase()
}

/// Extract a JSON array payload from an LLM reply (tolerating optional fenced blocks).
pub(super) fn extract_json_array(raw: &str) -> Option<Vec<Value>> {
    let start = raw.find('[')?;
    let end = raw.rfind(']')?;
    (end >= start)
        .then(|| serde_json::from_str::<Vec<Value>>(&raw[start..=end]).ok())
        .flatten()
}

/// Parse normalized label string from a blind judge JSON response.
pub(super) fn parse_judge_label(raw: &str) -> Option<String> {
    let end = raw.rfind('}')?;
    let start = raw[..=end].rfind('{')?;
    let v: Value = serde_json::from_str(&raw[start..=end]).ok()?;
    if let (Some(d), Some(u)) = (
        v.get("difficulty").and_then(Value::as_str),
        v.get("urgency").and_then(Value::as_str),
    ) {
        let (dl, ul) = (d.trim().to_ascii_lowercase(), u.trim().to_ascii_lowercase());
        if matches!(dl.as_str(), "l1" | "l2" | "l3")
            && matches!(ul.as_str(), "interactive" | "async")
        {
            return Some(format!("{dl}|{ul}"));
        }
    }
    v.get("label")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct VaultCase {
    pub(super) id: String,
    pub(super) prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) difficulty: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) urgency: Option<String>,
    pub(super) label: String,
    #[serde(default)]
    pub(super) trap_type: String,
    #[serde(default)]
    pub(super) source_family: String,
    #[serde(default)]
    pub(super) consensus_families: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) metamorphic_variant: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct RedTeamSummary {
    pub(super) red_team_model: String,
    pub(super) proposed: usize,
    pub(super) admitted: usize,
    pub(super) admitted_metamorphic: usize,
    pub(super) rejected_disagreement: usize,
    pub(super) rejected_duplicate: usize,
    pub(super) vault_total: usize,
    pub(super) admitted_ids: Vec<String>,
}

fn load_excluded_keys(csv: Option<&str>) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let Some(raw) = csv else { return keys };
    for path in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let Ok(txt) = fs::read_to_string(path) else {
            continue;
        };
        let Ok(arr) = serde_json::from_str::<Vec<Value>>(&txt) else {
            continue;
        };
        for item in arr {
            if let Some(p) = item.get("prompt").and_then(Value::as_str) {
                keys.insert(normalize_case_key(p));
            }
            if let Some(m) = item.get("metamorphic_variant").and_then(Value::as_str) {
                keys.insert(normalize_case_key(m));
            }
        }
    }
    keys
}

fn blind_judge(api_url: &str, judges: &[String], rubric: &str, prompt: &str) -> ConsensusVerdict {
    let user = format!("Rubric:\n{rubric}\n\nTask prompt to classify:\n{prompt}");
    let votes: Vec<JudgeVote> = std::thread::scope(|s| {
        let handles: Vec<_> = judges
            .iter()
            .map(|m| {
                s.spawn(|| {
                    call_llm(api_url, m, JUDGE_SYS, &user, true)
                        .ok()
                        .and_then(|r| parse_judge_label(&r))
                        .map(|label| JudgeVote {
                            family: infer_family(m),
                            label,
                        })
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect()
    });
    resolve_consensus(&votes, 2)
}

pub(super) struct RedTeamCfg<'a> {
    pub(super) api_url: &'a str,
    pub(super) red_team_model: &'a str,
    pub(super) judge_models: &'a [String],
    pub(super) rubric: &'a str,
    pub(super) vault_path: &'a Path,
    pub(super) exclude_csv: Option<&'a str>,
    pub(super) count: usize,
}

fn verify_metamorphic_variant(
    mv: Option<&str>,
    expected_label: &str,
    cfg: &RedTeamCfg<'_>,
) -> Option<String> {
    let mv = mv.map(str::trim).filter(|s| s.len() >= 10)?;
    match blind_judge(cfg.api_url, cfg.judge_models, cfg.rubric, mv) {
        ConsensusVerdict::Admitted { label, .. } if label == expected_label => Some(mv.to_string()),
        _ => None,
    }
}

struct JudgedProposal {
    prompt: String,
    trap_type: String,
    verdict: ConsensusVerdict,
    meta_var: Option<String>,
}

fn collect_unique_proposals(
    proposals: Vec<Value>,
    seen: &mut BTreeSet<String>,
    dup_count: &mut usize,
) -> Vec<(String, Option<String>, String)> {
    let mut out = Vec::new();
    for item in proposals {
        let Some(prompt) = item
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.len() >= 10)
        else {
            continue;
        };
        let key = normalize_case_key(prompt);
        if key.is_empty() || !seen.insert(key) {
            *dup_count += 1;
            continue;
        }
        let mv = item
            .get("metamorphic_variant")
            .and_then(Value::as_str)
            .map(str::to_string);
        let trap = item
            .get("trap_type")
            .and_then(Value::as_str)
            .unwrap_or("red_team")
            .to_string();
        out.push((prompt.to_string(), mv, trap));
    }
    out
}

/// Run one white-box cross-family red-team round + anti-poisoning consensus gate and update vault.
pub(super) fn run_red_team_round(
    code: &str,
    cfg: &RedTeamCfg<'_>,
) -> Result<RedTeamSummary, String> {
    let mut vault: Vec<VaultCase> = if cfg.vault_path.is_file() {
        serde_json::from_str(
            &fs::read_to_string(cfg.vault_path)
                .map_err(|e| format!("read vault {}: {e}", cfg.vault_path.display()))?,
        )
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut seen = load_excluded_keys(cfg.exclude_csv);
    for c in &vault {
        seen.insert(normalize_case_key(&c.prompt));
        if let Some(ref m) = c.metamorphic_variant {
            seen.insert(normalize_case_key(m));
        }
    }
    let user = format!(
        "Rubric:\n{}\n\nTarget implementation source code to break:\n```\n{}\n```\n\n\
         Generate {} diverse, realistic adversarial test cases (mix of Chinese and English) \
         that exploit real shortcuts or blind spots in the implementation above. \
         Avoid duplicating obvious existing phrases.",
        cfg.rubric, code, cfg.count
    );
    let raw = call_llm(cfg.api_url, cfg.red_team_model, RED_TEAM_SYS, &user, true)?;
    let proposals = extract_json_array(&raw).ok_or("red-team returned invalid JSON array")?;
    let mut sum = RedTeamSummary {
        red_team_model: cfg.red_team_model.to_string(),
        proposed: proposals.len(),
        ..Default::default()
    };
    let uniq_items = collect_unique_proposals(proposals, &mut seen, &mut sum.rejected_duplicate);
    let judged: Vec<JudgedProposal> = std::thread::scope(|s| {
        let hs: Vec<_> = uniq_items
            .iter()
            .map(|(prompt, mv, trap)| {
                s.spawn(|| {
                    let verdict = blind_judge(cfg.api_url, cfg.judge_models, cfg.rubric, prompt);
                    let meta_var = match &verdict {
                        ConsensusVerdict::Admitted { label, .. } => {
                            verify_metamorphic_variant(mv.as_deref(), label, cfg)
                        }
                        _ => None,
                    };
                    JudgedProposal {
                        prompt: prompt.clone(),
                        trap_type: trap.clone(),
                        verdict,
                        meta_var,
                    }
                })
            })
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let src_fam = infer_family(cfg.red_team_model);
    for jp in judged {
        let ConsensusVerdict::Admitted { label, families } = jp.verdict else {
            sum.rejected_disagreement += 1;
            continue;
        };
        let meta_var = jp.meta_var.filter(|mv| {
            let mk = normalize_case_key(mv);
            !mk.is_empty() && seen.insert(mk)
        });
        if meta_var.is_some() {
            sum.admitted_metamorphic += 1;
        }
        let (diff, urg) = match label.split_once('|') {
            Some((d, u)) => (Some(d.to_string()), Some(u.to_string())),
            None => (None, None),
        };
        let id = format!("RT{:03}", vault.len() + 1);
        sum.admitted += 1;
        sum.admitted_ids.push(id.clone());
        vault.push(VaultCase {
            id,
            prompt: jp.prompt,
            difficulty: diff,
            urgency: urg,
            label,
            trap_type: jp.trap_type,
            source_family: src_fam.clone(),
            consensus_families: families,
            metamorphic_variant: meta_var,
        });
    }
    if let Some(parent) = cfg.vault_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let body = serde_json::to_string_pretty(&vault).map_err(|e| e.to_string())?;
    fs::write(cfg.vault_path, format!("{body}\n"))
        .map_err(|e| format!("write vault {}: {e}", cfg.vault_path.display()))?;
    sum.vault_total = vault.len();
    Ok(sum)
}

pub(super) fn audit_verifier_cmd(args: &[String]) -> Result<i32, String> {
    let code = read_flag_file(args, "--code")?;
    let eval_cmd = flag(args, "--eval-cmd").ok_or("missing --eval-cmd <cmd>")?;
    let max_m: usize = flag(args, "--max-mutants")
        .and_then(|s| s.parse().ok())
        .unwrap_or(12);
    let min_kill: f64 = flag(args, "--min-kill-pct")
        .and_then(|s| s.parse().ok())
        .unwrap_or(70.0);
    let conc: usize = flag(args, "--concurrency")
        .and_then(|s| s.parse().ok())
        .unwrap_or(4)
        .clamp(1, 8);
    let target = EvalTarget {
        eval_cmd,
        workspace: flag(args, "--workspace").map(std::path::PathBuf::from),
        target_rel: flag(args, "--target"),
        worktree_root: flag(args, "--worktree-root").map_or_else(
            || std::env::temp_dir().join("spawn-evolve-mut"),
            std::path::PathBuf::from,
        ),
        vault_path: flag(args, "--adversarial-vault").map(std::path::PathBuf::from),
    };
    let base = run_eval(&target, &code, "dev");
    if !base.ok {
        return Err(format!(
            "baseline eval failed: {}",
            base.error.unwrap_or_default()
        ));
    }
    let mutants = generate_code_mutants(&code, max_m);
    let mut details = Vec::new();
    let mut pairs = Vec::new();
    for chunk in mutants.chunks(conc) {
        let batch: Vec<_> = std::thread::scope(|s| {
            let hs: Vec<_> = chunk
                .iter()
                .map(|m| {
                    s.spawn(|| {
                        let ev = run_eval(&target, &m.code, "dev");
                        let killed = !ev.ok
                            || ev.primary + 1e-6 < base.primary
                            || ev.tail + 1e-6 < base.tail
                            || ev
                                .case_verdicts
                                .iter()
                                .zip(&base.case_verdicts)
                                .any(|(a, b)| b.passed() && !a.passed());
                        (
                            m.id.clone(),
                            m.line,
                            m.rule.clone(),
                            killed,
                            ev.primary - base.primary,
                        )
                    })
                })
                .collect();
            hs.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        for (id, line, rule, killed, delta) in batch {
            pairs.push((id.clone(), killed));
            details.push(json!({"id": id, "line": line, "rule": rule, "killed": killed, "delta_primary": (delta * 100.0).round() / 100.0}));
        }
    }
    let report = summarize_mutation_audit(&pairs);
    let passed = report.total_mutants > 0 && report.kill_rate_pct >= min_kill;
    if args.iter().any(|a| a == "--json") {
        let out = json!({"ok": passed, "min_kill_pct": min_kill, "baseline_primary": base.primary, "report": report, "mutants": details});
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        println!(
            "audit-verifier: ok={passed} killed={}/{} ({:.1}%) min={min_kill:.1}% survived={:?}",
            report.killed, report.total_mutants, report.kill_rate_pct, report.survived
        );
    }
    Ok(i32::from(!passed))
}

pub(super) fn red_team_cmd(args: &[String]) -> Result<i32, String> {
    let code = read_flag_file(args, "--code")?;
    let rubric = read_flag_file(args, "--spec")?;
    let vault = flag(args, "--vault").ok_or("missing --vault <json>")?;
    let api_url = flag(args, "--api-url").unwrap_or_else(|| DEFAULT_API_URL.into());
    let rt_model =
        flag(args, "--red-team-model").unwrap_or_else(|| "kimi-k3-2-flash-261221".into());
    let raw_j = flag(args, "--judge-models")
        .unwrap_or_else(|| "deepseek-v4-1-flash-261214,kimi-k3-2-flash-261221".into());
    let judges: Vec<String> = raw_j
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let count: usize = flag(args, "--count")
        .and_then(|s| s.parse().ok())
        .unwrap_or(6);
    let exclude = flag(args, "--exclude-cases");
    let sum = run_red_team_round(
        &code,
        &RedTeamCfg {
            api_url: &api_url,
            red_team_model: &rt_model,
            judge_models: &judges,
            rubric: &rubric,
            vault_path: Path::new(&vault),
            exclude_csv: exclude.as_deref(),
            count,
        },
    )?;
    if args.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string_pretty(&sum).unwrap_or_default());
    } else {
        println!(
            "red-team: model={} proposed={} admitted={} (+{} metamorphic) disagreed={} dup={} vault_total={}",
            sum.red_team_model,
            sum.proposed,
            sum.admitted,
            sum.admitted_metamorphic,
            sum.rejected_disagreement,
            sum.rejected_duplicate,
            sum.vault_total
        );
    }
    Ok(0)
}
