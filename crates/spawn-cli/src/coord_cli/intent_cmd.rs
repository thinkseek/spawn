//! `spawn context intent check|adversarial-brief|witness-from-delivery`.

use std::cmp::Reverse;

use serde_json::{Value, json};
pub(crate) use spawn_core::coord::format_witness_dsl;
use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, Text, Witness, WitnessOracle,
    delivery_conservation_metrics, parse_intent_document, render_adversarial_brief,
    verify_intent_chain,
};

use super::{MAX_CHAIN_BUNDLE_BYTES, parse_json_capped, print_json, read_source_capped};
use crate::scorecard::time::{DAY_MS, format_rfc3339, parse_rfc3339, parse_span};

const SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["kind","author_id","reviewer_id"],"properties":{"kind":{"type":"object","additionalProperties":false,"required":["kind"],"properties":{"kind":{"enum":["adversarial_spec_gaming","blind_round_trip"]}}},"author_id":{"type":"string","minLength":1,"maxLength":120},"reviewer_id":{"type":"string","minLength":1,"maxLength":120,"description":"Must differ from author_id"},"surviving_exploits":{"type":"array","default":[],"items":{"type":"string","minLength":1,"maxLength":64}}}}"#;
pub(crate) const INTENT_USAGE: &str = "usage: spawn context intent check [--require-leaf-oracles] [--json] <file|->
       spawn context intent adversarial-brief (--node <id> <file|-> | --task <id>) [--json]
       spawn context intent witness-from-delivery [--report <file|->] [--since <time>] [--until <time>] [--mission N] [--format dsl|json] [--json]";

pub(super) type ViolationTuple = (String, Option<String>, String);

#[rustfmt::skip]
pub(super) fn violation_parts(v: &IntentViolation) -> ViolationTuple {
    let val = serde_json::to_value(v).unwrap_or_default();
    let code = val["type"].as_str().unwrap_or("intent_violation");
    let node = val["node_id"].as_str().or(val["parent_id"].as_str()).map(str::to_owned);
    (code.into(), node, format!("{code}: {val}"))
}

pub(crate) fn validate_intent_spec(spec: &IntentSpec, acc: &[Acceptance]) -> Result<(), String> {
    let vs = spawn_core::coord::contract_intent_violations(spec, acc, None);
    if vs.is_empty() {
        return Ok(());
    }
    let msg: Vec<_> = vs.iter().map(|v| violation_parts(v).2).collect();
    Err(format!("contract intent refused: {}", msg.join("; ")))
}

pub(super) fn contract_intent_violations(
    spec: &IntentSpec,
    acc: &[Acceptance],
) -> Vec<ViolationTuple> {
    spawn_core::coord::contract_intent_violations(spec, acc, None)
        .iter()
        .map(violation_parts)
        .collect()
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
fn adversarial_brief_node(spec: &IntentSpec) -> Value {
    let mut node = spec.clone();
    node.tightness_checks.clear();
    let (blind, gaming) = render_adversarial_brief(&node);
    let schema: Value = serde_json::from_str(SCHEMA).unwrap_or_default();
    json!({ "node": node, "blind_round_trip_prompt": blind, "adversarial_spec_gaming_prompt": gaming, "expected_tightness_receipt_schema": schema })
}

pub(crate) fn adversarial_brief_bytes(bytes: &[u8], node_id: &str) -> Result<Value, String> {
    let chain = parse_capped(bytes)?;
    let target = chain
        .nodes
        .iter()
        .find(|n| n.id.as_str() == node_id)
        .ok_or_else(|| format!("intent node '{node_id}' not found"))?;
    Ok(adversarial_brief_node(target))
}

#[rustfmt::skip]
fn adversarial_brief_command(rest: &[String]) -> Result<i32, String> {
    let (mut nid, mut tid, mut src, mut it) = (None::<String>, None::<String>, None::<String>, rest.iter());
    while let Some(a) = it.next() {
        if let Some(v) = a.strip_prefix("--node=") { if nid.replace(v.into()).is_some() { return Err(format!("duplicate --node\n{INTENT_USAGE}")); } }
        else if a == "--node" { let v = it.next().ok_or_else(|| format!("--node requires an id\n{INTENT_USAGE}"))?; if nid.replace(v.clone()).is_some() { return Err(format!("duplicate --node\n{INTENT_USAGE}")); } }
        else if let Some(v) = a.strip_prefix("--task=") { if tid.replace(v.into()).is_some() { return Err(format!("duplicate --task\n{INTENT_USAGE}")); } }
        else if a == "--task" { let v = it.next().ok_or_else(|| format!("--task requires an id\n{INTENT_USAGE}"))?; if tid.replace(v.clone()).is_some() { return Err(format!("duplicate --task\n{INTENT_USAGE}")); } }
        else if a == "--json" {}
        else if matches!(a.as_str(), "-h" | "--help") { return Err(INTENT_USAGE.into()); }
        else if a != "-" && a.starts_with('-') { return Err(format!("unknown flag {a}\n{INTENT_USAGE}")); }
        else if src.replace(a.clone()).is_some() { return Err(INTENT_USAGE.into()); }
    }
    if let Some(raw_id) = tid {
        if nid.is_some() || src.is_some() { return Err(format!("cannot combine --task with --node or a file\n{INTENT_USAGE}")); }
        let id = raw_id.parse::<i64>().ok().filter(|&n| n > 0).ok_or_else(|| format!("--task {raw_id}: expected positive task id"))?;
        let held = crate::open_store()?.task_contract_held(id).map_err(|e| e.to_string())?.ok_or_else(|| format!("task {id} has no active contract"))?;
        let spec = held.contract.intent.as_ref().ok_or_else(|| format!("task {id} contract has no intent"))?;
        print_json(&adversarial_brief_node(spec));
        return Ok(0);
    }
    let id = nid.filter(|s| !s.trim().is_empty()).ok_or_else(|| format!("--node <id> or --task <id> is required\n{INTENT_USAGE}"))?;
    let raw = read_source_capped(&src.ok_or(INTENT_USAGE)?, MAX_CHAIN_BUNDLE_BYTES, "an intent document")?;
    print_json(&adversarial_brief_bytes(&raw, id.trim())?);
    Ok(0)
}

#[rustfmt::skip]
fn clip_bytes(s: &str, max: usize) -> String {
    if s.len() <= max { return s.to_string(); }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) { end -= 1; }
    s[..end].to_string()
}

#[rustfmt::skip]
fn push_ce(out: &mut Vec<Witness>, id: &str, metric: &str, claim: &str) {
    let (Ok(id), Ok(claim), Ok(metric)) = (Text::new(clip_bytes(id, 64)), Text::new(clip_bytes(claim, 400)), Text::new(clip_bytes(metric, 120))) else { return; };
    out.push(Witness::Counterexample { id, claim, oracle: Some(WitnessOracle::Conservation { metric, max_violation: 0 }) });
}

#[rustfmt::skip]
pub(crate) fn witnesses_from_report(report: &Value) -> Vec<Witness> {
    let (mut out, m) = (Vec::new(), delivery_conservation_metrics(report));
    if let Some(&g) = m.get("wall_gap_ms").filter(|&&n| n > 0) {
        push_ce(&mut out, "wall_gap_zero", "wall_gap_ms", &format!("wall_gap_ms={g} must conserve to 0"));
    }
    if let Some(&u) = m.get("unclassified_events").filter(|&&n| n > 0) {
        push_ce(&mut out, "zero_unclassified_events", "unclassified_events", &format!("{u} unclassified event(s) must conserve to 0"));
    }
    if let Some(&a) = m.get("ambiguous_actors").filter(|&&n| n > 0) {
        push_ce(&mut out, "zero_ambiguous_actors", "ambiguous_actors", &format!("{a} ambiguous actor attribution(s)"));
    }
    let mut fails: Vec<_> = m.iter().filter_map(|(k, &n)| k.strip_prefix("failure_").map(|s| (s, n))).collect();
    fails.sort_by_key(|&(s, n)| (Reverse(n), s));
    for (slug, n) in fails.into_iter().take(2) {
        push_ce(&mut out, &format!("fail_{slug}"), &format!("failure_{slug}"), &format!("{n} {slug} failure(s); keep at 0"));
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
        if !matches!(k, "report" | "since" | "until" | "mission" | "format") { return Err(format!("unknown flag --{k}\n{INTENT_USAGE}")); }
    }
    let fmt = flags.get("format");
    let as_json = match (flags.switch("json"), fmt.as_deref()) {
        (true, Some("dsl")) => return Err(format!("cannot combine --format dsl with --json\n{INTENT_USAGE}")),
        (true, None | Some("json")) | (false, Some("json")) => true,
        (false, None | Some("dsl")) => false,
        (_, Some(other)) => return Err(format!("--format {other}: expected dsl or json\n{INTENT_USAGE}")),
    };
    let (since_ms, until_ms, mission_id, rep) = if let Some(src) = flags.get("report") {
        if ["since", "until", "mission"].iter().any(|k| flags.get(k).is_some()) {
            return Err(format!("cannot combine --report with --since/--until/--mission\n{INTENT_USAGE}"));
        }
        let raw = read_source_capped(&src, MAX_CHAIN_BUNDLE_BYTES, "a delivery outcome report")?;
        let rep: Value = parse_json_capped(&raw, MAX_CHAIN_BUNDLE_BYTES, "a delivery outcome report")?;
        if !rep.is_object() { return Err("a delivery outcome report must be a JSON object".into()); }
        (rep["since_ms"].clone(), rep["until_ms"].clone(), rep["mission_id"].clone(), rep)
    } else {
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
        (json!(since_ms), json!(until_ms), json!(mission), rep)
    };
    let ws = witnesses_from_report(&rep);
    if as_json { print_json(&json!({ "since_ms": since_ms, "until_ms": until_ms, "mission_id": mission_id, "witnesses": ws })); }
    else { for w in &ws { println!("{}", format_witness_dsl(w)); } }
    Ok(0)
}
