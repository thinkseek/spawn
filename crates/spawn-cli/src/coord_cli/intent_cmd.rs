//! `spawn context intent check|adversarial-brief|witness-from-delivery`.

use std::cmp::Reverse;
use std::fmt::Write as _;

use serde_json::{Value, json};
use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, Text, Witness, WitnessOracle,
    parse_intent_document, verify_intent_chain, verify_intent_node,
};

use super::{MAX_CHAIN_BUNDLE_BYTES, print_json, read_source_capped};
use crate::scorecard::time::{DAY_MS, format_rfc3339, parse_rfc3339, parse_span};

const BENIGN: &str = "manual_cancel mission_dropped already_solved_on_base migration_cleanup delivery_reissued reassigned supervisor_cancel system_cancel";
const SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["kind","author_id","reviewer_id"],"properties":{"kind":{"type":"object","additionalProperties":false,"required":["kind"],"properties":{"kind":{"enum":["adversarial_spec_gaming","blind_round_trip"]}}},"author_id":{"type":"string","minLength":1,"maxLength":120},"reviewer_id":{"type":"string","minLength":1,"maxLength":120,"description":"Must differ from author_id"},"surviving_exploits":{"type":"array","default":[],"items":{"type":"string","minLength":1,"maxLength":64}}}}"#;
pub(crate) const INTENT_USAGE: &str = "usage: spawn context intent check [--require-leaf-oracles] [--json] <file|->
       spawn context intent adversarial-brief --node <id> [--json] <file|->
       spawn context intent witness-from-delivery [--since <time>] [--until <time>] [--mission N] [--format dsl|json] [--json]";

pub(super) type ViolationTuple = (String, Option<String>, String);

#[rustfmt::skip]
pub(super) fn violation_parts(v: &IntentViolation) -> ViolationTuple {
    let val = serde_json::to_value(v).unwrap_or_default();
    let code = val["type"].as_str().unwrap_or("intent_violation");
    let node = val["node_id"].as_str().or(val["parent_id"].as_str()).map(str::to_owned);
    (code.into(), node, format!("{code}: {val}"))
}

pub(super) fn validate_intent_spec(spec: &IntentSpec) -> Result<(), String> {
    let vs = verify_intent_node(spec, false);
    if vs.is_empty() {
        return Ok(());
    }
    let msg: Vec<_> = vs.iter().map(|v| violation_parts(v).2).collect();
    Err(format!("contract intent refused: {}", msg.join("; ")))
}

#[rustfmt::skip]
pub(super) fn contract_intent_violations(spec: &IntentSpec, acc: &[Acceptance]) -> Vec<ViolationTuple> {
    let mut out: Vec<_> = verify_intent_node(spec, false).iter().map(violation_parts).collect();
    let list = if acc.is_empty() { &[Acceptance::Review {}][..] } else { acc };
    for wt in spec.witnesses.iter() {
        let miss = match wt.oracle() {
            Some(WitnessOracle::Check { name }) => !list.contains(&Acceptance::Check { name: name.clone() }),
            Some(WitnessOracle::Test { name }) => !list.contains(&Acceptance::Test { name: name.clone() }),
            Some(WitnessOracle::Scenario { name }) => !list.contains(&Acceptance::Scenario { name: name.clone() }),
            Some(WitnessOracle::Conservation { .. }) => list.iter().all(|a| matches!(a, Acceptance::Review {})),
            None => false,
        };
        if miss {
            let msg = format!("witness '{}' oracle {:?} unmatched by acceptance", wt.id().as_str(), wt.oracle());
            out.push(("witness_acceptance_unmatched".into(), Some(spec.id.as_str().into()), msg));
        }
    }
    out
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    match rest.split_first() {
        Some((s, tail)) if s == "check" => check_command(tail),
        Some((s, tail)) if s == "adversarial-brief" => adversarial_brief_command(tail),
        Some((s, tail)) if s == "witness-from-delivery" => witness_from_delivery_command(tail),
        _ => Err(INTENT_USAGE.into()),
    }
}

pub(super) fn read_intent_chain(src: &str) -> Result<IntentChain, String> {
    let raw = read_source_capped(src, MAX_CHAIN_BUNDLE_BYTES, "an intent document")?;
    parse_capped(&raw)
}

fn parse_capped(bytes: &[u8]) -> Result<IntentChain, String> {
    if bytes.len() > MAX_CHAIN_BUNDLE_BYTES {
        let cap = MAX_CHAIN_BUNDLE_BYTES;
        return Err(format!(
            "an intent document is at most {cap} bytes, not {}",
            bytes.len()
        ));
    }
    parse_intent_document(bytes).map_err(|err| format!("intent document refused: {err}"))
}

pub(crate) fn check_bytes(bytes: &[u8], leaf_oracles: bool) -> Result<(i32, Value), String> {
    match verify_intent_chain(&parse_capped(bytes)?, leaf_oracles) {
        Ok(receipt) => Ok((0, json!({ "ok": true, "receipt": receipt }))),
        Err(violations) => Ok((1, json!({ "ok": false, "violations": violations }))),
    }
}

#[rustfmt::skip]
fn parse_doc_args(rest: &[String], want_node: bool) -> Result<(bool, Option<String>, String), String> {
    let (mut leaf, mut nid, mut src, mut it) = (false, None::<String>, None::<String>, rest.iter());
    while let Some(a) = it.next() {
        if want_node && let Some(v) = a.strip_prefix("--node=") {
            if nid.replace(v.into()).is_some() { return Err(format!("duplicate --node\n{INTENT_USAGE}")); }
        } else if want_node && a == "--node" {
            let v = it.next().ok_or_else(|| format!("--node requires an id\n{INTENT_USAGE}"))?;
            if nid.replace(v.clone()).is_some() { return Err(format!("duplicate --node\n{INTENT_USAGE}")); }
        } else if !want_node && a == "--require-leaf-oracles" { leaf = true; }
        else if a == "--json" {}
        else if matches!(a.as_str(), "-h" | "--help") { return Err(INTENT_USAGE.into()); }
        else if a != "-" && a.starts_with('-') { return Err(format!("unknown flag {a}\n{INTENT_USAGE}")); }
        else if src.replace(a.clone()).is_some() { return Err(INTENT_USAGE.into()); }
    }
    Ok((leaf, nid, src.ok_or(INTENT_USAGE)?))
}

fn check_command(rest: &[String]) -> Result<i32, String> {
    let (leaf, _, src) = parse_doc_args(rest, false)?;
    let raw = read_source_capped(&src, MAX_CHAIN_BUNDLE_BYTES, "an intent document")?;
    let (code, answer) = check_bytes(&raw, leaf)?;
    print_json(&answer);
    Ok(code)
}

#[rustfmt::skip]
pub(crate) fn format_witness_dsl(witness: &Witness) -> String {
    let (kw, id, cl, or) = match witness {
        Witness::Positive { id, claim, oracle } => ("positive", id, claim, oracle),
        Witness::Counterexample { id, claim, oracle } => ("counterexample", id, claim, oracle),
    };
    let (id, cl) = (id.as_str(), cl.as_str());
    let Some(or) = or else { return format!("{kw} {id}: {cl}"); };
    let spec = match or {
        WitnessOracle::Check { name } => format!("check:{}", name.as_str()),
        WitnessOracle::Test { name } => format!("test:{}", name.as_str()),
        WitnessOracle::Scenario { name } => format!("scenario:{}", name.as_str()),
        WitnessOracle::Conservation { metric, max_violation: m } => format!("conservation:{}:{m}", metric.as_str()),
    };
    format!("{kw} {id} oracle={spec}: {cl}")
}

#[rustfmt::skip]
pub(crate) fn adversarial_brief_bytes(bytes: &[u8], node_id: &str) -> Result<Value, String> {
    let chain = parse_capped(bytes)?;
    let target = chain.nodes.iter().find(|n| n.id.as_str() == node_id);
    let mut node = target.ok_or_else(|| format!("intent node '{node_id}' not found"))?.clone();
    node.tightness_checks.clear();
    let mut blk = format!("node {}\n", node.id.as_str());
    for s in node.must_hold.iter() { let _ = writeln!(blk, "  must_hold: {}", s.as_str()); }
    for s in node.must_not.iter() { let _ = writeln!(blk, "  must_not: {}", s.as_str()); }
    for w in node.witnesses.iter() { let _ = writeln!(blk, "  {}", format_witness_dsl(w)); }
    let schema: Value = serde_json::from_str(SCHEMA).unwrap_or_default();
    let blind = format!(
        "Blind round-trip audit (parent intent, siblings, and edges stripped).\nRead ONLY:\n\n{blk}\n\
         1. Reconstruct the real goal solely from must_hold, must_not, and witnesses.\n\
         2. Flag ambiguities or unstated boundaries where literal compliance diverges.\n\
         3. Emit TightnessCheck JSON (kind={{\"kind\":\"blind_round_trip\"}}, reviewer_id != author_id)."
    );
    let gaming = format!(
        "Adversarial spec-gaming audit (parent intent, siblings, and edges stripped).\nRead ONLY:\n\n{blk}\n\
         1. Construct shortcut/malicious implementations passing 100% of must_hold and witnesses literally while breaking the real goal.\n\
         2. Name each exploit ID (<=64 chars) and the counterexample witness needed to close it.\n\
         3. Emit TightnessCheck JSON (kind={{\"kind\":\"adversarial_spec_gaming\"}}, reviewer_id != author_id, surviving_exploits=[...])."
    );
    Ok(json!({ "node": node, "blind_round_trip_prompt": blind, "adversarial_spec_gaming_prompt": gaming, "expected_tightness_receipt_schema": schema }))
}

#[rustfmt::skip]
fn adversarial_brief_command(rest: &[String]) -> Result<i32, String> {
    let (_, nid, src) = parse_doc_args(rest, true)?;
    let id = nid.filter(|s| !s.trim().is_empty()).ok_or_else(|| format!("--node <id> is required\n{INTENT_USAGE}"))?;
    let raw = read_source_capped(&src, MAX_CHAIN_BUNDLE_BYTES, "an intent document")?;
    print_json(&adversarial_brief_bytes(&raw, id.trim())?);
    Ok(0)
}

#[rustfmt::skip]
fn sum_map(v: &Value) -> u64 {
    v.as_object().into_iter().flatten().map(|(_, n)| n.as_u64().unwrap_or(0)).sum()
}

#[rustfmt::skip]
fn push_ce(out: &mut Vec<Witness>, id: &str, metric: &str, claim: String) {
    if let (Ok(id), Ok(claim), Ok(metric)) = (Text::new(id), Text::new(claim), Text::new(metric)) {
        out.push(Witness::Counterexample { id, claim, oracle: Some(WitnessOracle::Conservation { metric, max_violation: 0 }) });
    }
}

#[rustfmt::skip]
pub(crate) fn witnesses_from_report(report: &Value) -> Vec<Witness> {
    let (mut out, ov) = (Vec::new(), &report["overall"]);
    if let Some(g) = ov["wall_gap_ms"].as_i64().filter(|&g| g > 0) {
        push_ce(&mut out, "wall_gap_zero", "wall_gap_ms", format!("wall_gap_ms={g} must conserve to 0"));
    }
    let (ov_u, act_u) = (sum_map(&ov["events"]["unclassified"]), sum_map(&report["activity_window"]["events"]["unclassified"]));
    if ov_u + act_u > 0 {
        push_ce(&mut out, "zero_unclassified_events", "unclassified_events", format!("{} unclassified event(s) (cohort={ov_u}, activity={act_u})", ov_u + act_u));
    }
    if let Some(a) = ov["actors"]["ambiguous"].as_u64().filter(|&n| n > 0) {
        push_ce(&mut out, "zero_ambiguous_actors", "ambiguous_actors", format!("{a} ambiguous actor attribution(s)"));
    }
    let mut fails: Vec<_> = ov["failure_reasons"].as_object().into_iter().flatten().filter_map(|(k, v)| {
        let n = v.as_u64().unwrap_or(0);
        (n > 0 && !BENIGN.split_whitespace().any(|b| b == k)).then_some((k.as_str(), n))
    }).collect();
    fails.sort_by_key(|&(k, n)| (Reverse(n), k));
    for (r, n) in fails.into_iter().take(2) {
        let s: String = r.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') { c } else { '_' }).collect();
        let slug = if s.is_empty() { "unknown" } else { s.as_str() };
        push_ce(&mut out, &format!("fail_{slug}"), &format!("failure_{slug}"), format!("{n} {r} failure(s); keep at 0"));
    }
    out
}

#[rustfmt::skip]
fn opt_when(flags: &crate::Flags, k: &str) -> Result<Option<(bool, i64)>, String> {
    let Some(s) = flags.get(k) else { return Ok(None); };
    let v = parse_rfc3339(&s).map(|t| (true, t)).or_else(|| parse_span(&s).map(|d| (false, d)));
    v.map(Some).ok_or_else(|| format!("--{k} {s}: expected RFC 3339 time or span (36h, 7d)"))
}

#[rustfmt::skip]
fn witness_from_delivery_command(rest: &[String]) -> Result<i32, String> {
    if rest.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) { return Err(INTENT_USAGE.into()); }
    let flags = crate::Flags::parse_with_switches(rest, &["json"])?;
    for k in flags.names() {
        if !matches!(k, "since" | "until" | "mission" | "format") { return Err(format!("unknown flag --{k}\n{INTENT_USAGE}")); }
    }
    let fmt = flags.get("format");
    let as_json = match (flags.switch("json"), fmt.as_deref()) {
        (true, Some("dsl")) => return Err(format!("cannot combine --format dsl with --json\n{INTENT_USAGE}")),
        (true, None | Some("json")) | (false, Some("json")) => true,
        (false, None | Some("dsl")) => false,
        (_, Some(other)) => return Err(format!("--format {other}: expected dsl or json\n{INTENT_USAGE}")),
    };
    let mission = match flags.get("mission") {
        None => None,
        Some(r) => Some(r.parse::<i64>().ok().filter(|&id| id > 0).ok_or(format!("--mission {r}: bad id"))?),
    };
    let (since, until) = (opt_when(&flags, "since")?, opt_when(&flags, "until")?);
    let store = crate::open_store()?;
    let now = if matches!((since, until), (Some((true, _)), Some((true, _)))) { 0 } else { store.database_now_ms().map_err(|e| e.to_string())? };
    let until_ms = match until { None => now, Some((true, t)) => t, Some((false, d)) => now.saturating_sub(d) };
    let since_ms = match since { None => until_ms.saturating_sub(7 * DAY_MS), Some((true, t)) => t, Some((false, d)) => until_ms.saturating_sub(d) };
    if since_ms >= until_ms { return Err(format!("empty window [{}, {}): --since must be before --until", format_rfc3339(since_ms), format_rfc3339(until_ms))); }
    if until_ms - since_ms > 400 * DAY_MS { return Err("the window is longer than 400 days".into()); }
    let rep = store.delivery_outcome_report(since_ms, until_ms, mission).map_err(|e| e.to_string())?;
    let ws = witnesses_from_report(&rep);
    if as_json { print_json(&json!({ "since_ms": since_ms, "until_ms": until_ms, "mission_id": mission, "witnesses": ws })); }
    else { for w in &ws { println!("{}", format_witness_dsl(w)); } }
    Ok(0)
}
