//! Unified intent specification DSL, node clarity rules, and refinement proofs.
use super::chain::{ChainViolation, canonical_principal, find_cycles};
use super::contract::{Acceptance, TaskContract};
use super::digest::Sha256;
use super::text::{NonEmpty, Text};
use super::wire::{Canonical, digest_canonical};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap as Map, BTreeSet as Set};

macro_rules! doc_structs { ($($(#[$m:meta])* $n:ident { $($(#[$fm:meta])* $f:ident : $t:ty),* $(,)? };)*) => { $($(#[$m])* #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(deny_unknown_fields)] pub struct $n { $(#[doc = stringify!($f)] $(#[$fm])* pub $f: $t,)* } impl $n { fn new($($f: $t),*) -> Self { Self { $($f),* } } })* }; }
macro_rules! doc_enums { ($($(#[$m:meta])* $tag:literal $n:ident { $($v:ident { $($(#[$fm:meta])* $f:ident : $t:ty),* $(,)? }),* $(,)? };)*) => { $($(#[$m])* #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(tag = $tag, rename_all = "snake_case", deny_unknown_fields)] pub enum $n { $(#[doc = stringify!($v)] $v { $(#[doc = stringify!($f)] $(#[$fm])* $f: $t,)* },)* })* }; }
macro_rules! emit { ($out:expr => $v:ident { $($f:ident : $val:expr),* $(,)? }) => { $out.push(IntentViolation::$v { $($f: $val),* }) }; ($c:expr => $out:expr, $v:ident { $($f:ident : $val:expr),* $(,)? }) => { if $c { $out.push(IntentViolation::$v { $($f: $val),* }); } }; }
doc_enums! {
    #[doc = "Machine-checkable oracle anchoring a [`Witness`]."] #[derive(Hash)] "kind" WitnessOracle { Check { name: Text<200> }, Test { name: Text<200> }, Scenario { name: Text<200> }, Conservation { metric: Text<120>, max_violation: u64 } };
    #[doc = "Falsifiable witness pinning the positive or negative boundary of an [`IntentSpec`]."] "polarity" Witness { Positive { id: Text<64>, claim: Text<400>, #[serde(default, skip_serializing_if = "Option::is_none")] oracle: Option<WitnessOracle> }, Counterexample { id: Text<64>, claim: Text<400>, #[serde(default, skip_serializing_if = "Option::is_none")] oracle: Option<WitnessOracle> } };
    #[doc = "Independent cross-model tightness audit kind."] #[derive(Copy)] "kind" TightnessCheckKind { AdversarialSpecGaming {}, BlindRoundTrip {} };
    #[doc = "Closed set of mechanical intent clarity and refinement violations."] "type" IntentViolation { DuplicateNodeId { node_id: Text<120> }, MissingPositiveWitness { node_id: Text<120> }, MissingCounterexampleWitness { node_id: Text<120> }, DuplicateWitnessId { node_id: Text<120>, witness_id: Text<64> }, BoundaryOverlap { node_id: Text<120>, claim: Text<400> }, UnanchoredWitness { node_id: Text<120>, witness_id: Text<64> }, InvalidConservationMetric { node_id: Text<120>, witness_id: Text<64>, metric: Text<120> }, SelfReviewedTightness { node_id: Text<120>, actor_id: Text<120> }, UnclosedExploit { node_id: Text<120>, exploit_id: Text<64> }, MissingNode { node_id: Text<120> }, DuplicateChild { parent_id: Text<120>, child_id: Text<120> }, SelfRefinement { node_id: Text<120> }, ParentMustNotDropped { parent_id: Text<120>, child_id: Text<120>, must_not: Text<400> }, ParentMustHoldUncovered { parent_id: Text<120>, must_hold: Text<400> }, ParentWitnessUncovered { parent_id: Text<120>, witness_id: Text<64> }, UnknownCoverWitness { parent_id: Text<120>, witness_id: Text<64> }, ChildMissingMappedWitness { parent_id: Text<120>, child_id: Text<120>, witness_id: Text<64> }, WitnessClaimDrifted { parent_id: Text<120>, child_id: Text<120>, witness_id: Text<64> }, WitnessOracleDowngraded { parent_id: Text<120>, child_id: Text<120>, witness_id: Text<64> }, OrphanChildNode { parent_id: Text<120>, child_id: Text<120> }, SiblingSemanticDuplicate { parent_id: Text<120>, left_child: Text<120>, right_child: Text<120> }, RefinementCycle { node_id: Text<120> }, DisconnectedNode { node_id: Text<120> }, WitnessAcceptanceUnmatched { node_id: Text<120>, witness_id: Text<64>, oracle: WitnessOracle }, MissingChildIntent { parent_id: Text<120>, child_task: i64 }, ReceiptEncoding { reason: String } };
}
doc_structs! {
    #[doc = "Cross-model tightness audit record on an [`IntentSpec`]."] TightnessCheck { kind: TightnessCheckKind, author_id: Text<120>, reviewer_id: Text<120>, #[serde(default, skip_serializing_if = "Vec::is_empty")] surviving_exploits: Vec<Text<64>> };
    #[doc = "Structured intent node with observable goals, explicit boundaries, and witnesses."] IntentSpec { id: Text<120>, must_hold: NonEmpty<Vec<Text<400>>>, must_not: NonEmpty<Vec<Text<400>>>, witnesses: NonEmpty<Vec<Witness>>, #[serde(default, skip_serializing_if = "Vec::is_empty")] tightness_checks: Vec<TightnessCheck> };
    #[doc = "Refinement edge decomposing a parent intent node into child nodes."] RefinementEdge { parent_id: Text<120>, child_ids: NonEmpty<Vec<Text<120>>>, witness_map: Map<Text<64>, NonEmpty<Vec<Text<120>>>> };
    #[doc = "Complete intent DAG combining nodes and refinement edges."] IntentChain { nodes: NonEmpty<Vec<IntentSpec>>, #[serde(default, skip_serializing_if = "Vec::is_empty")] edges: Vec<RefinementEdge> };
    #[doc = "Deterministic receipt emitted when an [`IntentChain`] passes verification."] IntentReceipt { node_count: usize, edge_count: usize, chain_digest: Sha256 };
}
impl Canonical for IntentSpec {}
impl Witness {
    /// Witness identifier.
    pub fn id(&self) -> &Text<64> {
        let (Self::Positive { id, .. } | Self::Counterexample { id, .. }) = self;
        id
    }
    /// Optional oracle attached to this witness.
    pub fn oracle(&self) -> Option<&WitnessOracle> {
        let (Self::Positive { oracle, .. } | Self::Counterexample { oracle, .. }) = self;
        oracle.as_ref()
    }
    /// Whether this witness has positive polarity.
    pub fn is_positive(&self) -> bool {
        matches!(self, Self::Positive { .. })
    }
    /// Witness falsifiable claim.
    pub fn claim(&self) -> &Text<400> {
        let (Self::Positive { claim, .. } | Self::Counterexample { claim, .. }) = self;
        claim
    }
}
type Nodes<'a> = Map<&'a str, &'a IntentSpec>;
type Links<'a> = [(Sha256, &'a TaskContract)];
type ChainRes = Result<IntentReceipt, Vec<IntentViolation>>;
type CVs = Vec<ChainViolation>;
pub(super) fn norm_text(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !matches!(ch, '.' | ',' | ';' | ':' | '!' | '?'))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
fn valid_metric(raw: &str) -> bool {
    !raw.is_empty()
        && raw.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}
pub(super) fn model_family(raw: &str) -> String {
    let canonical = canonical_principal(raw);
    let toks: Vec<&str> = canonical
        .split(|ch: char| matches!(ch, '-' | '_' | '.' | ':' | '/') || ch.is_whitespace())
        .filter(|tok| !tok.is_empty())
        .collect();
    let Some(&first) = toks.first() else {
        return String::new();
    };
    if matches!(
        first,
        "claude" | "gpt" | "gemini" | "deepseek" | "seed" | "qwen" | "llama" | "o1" | "o3" | "o4"
    ) {
        return first.to_string();
    }
    let is_version = |tok: &str| {
        let stripped = tok.strip_prefix('v').unwrap_or(tok);
        !stripped.is_empty() && stripped.bytes().all(|b| b.is_ascii_digit())
    };
    let mut end = toks.len();
    while end > 1 && is_version(toks[end - 1]) {
        end -= 1;
    }
    toks[..end].join("-")
}
fn find_w<'a>(nd: &'a IntentSpec, pw: &Witness) -> Option<&'a Witness> {
    nd.witnesses
        .iter()
        .find(|w| w.id() == pw.id() && w.is_positive() == pw.is_positive())
}
fn ne<T>(items: Vec<T>, msg: &str) -> Result<NonEmpty<Vec<T>>, String> {
    NonEmpty::new(items).map_err(|_| msg.to_string())
}
fn txt<const N: usize>(raw: &str, ln: usize) -> Result<Text<N>, String> {
    Text::new(raw.trim()).map_err(|err| format!("line {ln}: {err}"))
}
fn csv<const N: usize>(raw: &str, ln: usize) -> Result<NonEmpty<Vec<Text<N>>>, String> {
    let items: Result<Vec<_>, _> = raw.split(',').map(|s| txt(s, ln)).collect();
    ne(items?, &format!("line {ln}: empty"))
}
fn parse_witness(rest: &str, pos: bool, ln: usize) -> Result<Witness, String> {
    let bad = || format!("line {ln}: witness");
    let (wid, oracle, cl) = if let Some((hd, af)) = rest.split_once("oracle=")
        && !hd.contains(':')
    {
        let (tk, tl) = af.split_once(char::is_whitespace).unwrap_or((af, ""));
        let (sp, cl) = match tk.strip_suffix(':') {
            Some(s) => (s, tl),
            None => (tk, tl.trim_start().strip_prefix(':').ok_or_else(bad)?),
        };
        let (kind, arg) = sp.split_once(':').ok_or_else(bad)?;
        let or = if kind == "conservation" {
            let (ms, mv) = arg.split_once(':').unwrap_or((arg, "0"));
            let (metric, max_violation) = (txt(ms, ln)?, mv.trim().parse().map_err(|_| bad())?);
            WitnessOracle::Conservation {
                metric,
                max_violation,
            }
        } else {
            let name = txt(arg, ln)?;
            match kind {
                "check" => WitnessOracle::Check { name },
                "test" => WitnessOracle::Test { name },
                "scenario" => WitnessOracle::Scenario { name },
                _ => return Err(bad()),
            }
        };
        (hd, Some(or), cl)
    } else {
        let (hd, cl) = rest.split_once(':').ok_or_else(bad)?;
        (hd, None, cl)
    };
    let (id, claim) = (txt(wid, ln)?, txt(cl, ln)?);
    if id.as_str().contains(char::is_whitespace) {
        return Err(bad());
    }
    if pos {
        Ok(Witness::Positive { id, claim, oracle })
    } else {
        Ok(Witness::Counterexample { id, claim, oracle })
    }
}
fn quoted_words(rest: &str) -> Result<Vec<String>, ()> {
    let (mut out, mut cur, mut quoted) = (Vec::new(), String::new(), false);
    for ch in rest.chars() {
        match ch {
            '"' => quoted = !quoted,
            ch if ch.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            ch => cur.push(ch),
        }
    }
    if quoted {
        return Err(());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}
fn parse_tightness(rest: &str, ln: usize) -> Result<TightnessCheck, String> {
    let bad = || format!("line {ln}: tightness");
    let words = quoted_words(rest).map_err(|()| bad())?;
    let mut parts = words.iter();
    let kind = match parts.next().map(String::as_str) {
        Some("adversarial_spec_gaming") => TightnessCheckKind::AdversarialSpecGaming {},
        Some("blind_round_trip") => TightnessCheckKind::BlindRoundTrip {},
        _ => return Err(bad()),
    };
    let (mut au, mut rv, mut ex) = (None, None, Vec::new());
    for tok in parts {
        match tok.split_once('=') {
            Some(("author", val)) if au.is_none() => au = Some(txt(val, ln)?),
            Some(("reviewer", val)) if rv.is_none() => rv = Some(txt(val, ln)?),
            Some(("exploits", val)) if !val.is_empty() => ex = csv(val, ln)?.into_inner(),
            Some(("exploits", "")) => {}
            _ => return Err(bad()),
        }
    }
    let (au, rv) = (au.ok_or_else(bad)?, rv.ok_or_else(bad)?);
    Ok(TightnessCheck::new(kind, au, rv, ex))
}
/// Parse the human/LLM-friendly `.intent` DSL into an [`IntentChain`].
pub fn parse_intent_dsl(src: &str) -> Result<IntentChain, String> {
    let (mut raw, mut edges, mut in_edge) = (Vec::new(), Vec::new(), false);
    for (idx, line) in src.lines().enumerate() {
        let (ln, line) = (idx + 1, line.trim());
        let bad = || format!("line {ln}: syntax");
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (kw, arg) = match line.split_once(':') {
            Some((k, v)) if matches!(k.trim(), "must_hold" | "must_not") => (k.trim(), v),
            _ => line.split_once(char::is_whitespace).ok_or_else(bad)?,
        };
        match (in_edge, kw) {
            (_, "node") if !arg.trim().contains(char::is_whitespace) => {
                raw.push((txt(arg, ln)?, vec![], vec![], vec![], vec![]));
                in_edge = false;
            }
            (_, "refine") => {
                let (pid, cs) = arg.split_once("->").ok_or_else(bad)?;
                edges.push(RefinementEdge::new(txt(pid, ln)?, csv(cs, ln)?, Map::new()));
                in_edge = true;
            }
            (true, "cover") => {
                let (wid, cs) = arg.split_once("->").ok_or_else(bad)?;
                let map = &mut edges.last_mut().expect("edge").witness_map;
                map.insert(txt(wid, ln)?, csv(cs, ln)?)
                    .is_none()
                    .then_some(())
                    .ok_or_else(bad)?;
            }
            (false, "inherit") => {
                let pid = txt::<120>(arg, ln)?;
                let inherited = raw
                    .iter()
                    .find(|n| n.0 == pid)
                    .map(|n| n.2.clone())
                    .ok_or_else(bad)?;
                let nd = raw.last_mut().ok_or_else(bad)?;
                for mn in inherited {
                    if !nd
                        .2
                        .iter()
                        .any(|e: &Text<400>| norm_text(e.as_str()) == norm_text(mn.as_str()))
                    {
                        nd.2.push(mn);
                    }
                }
            }
            (false, _) => {
                let nd = raw.last_mut().ok_or_else(bad)?;
                match kw {
                    "must_hold" => nd.1.push(txt(arg, ln)?),
                    "must_not" => nd.2.push(txt(arg, ln)?),
                    "positive" => nd.3.push(parse_witness(arg, true, ln)?),
                    "counterexample" => nd.3.push(parse_witness(arg, false, ln)?),
                    "tightness" => nd.4.push(parse_tightness(arg, ln)?),
                    _ => return Err(bad()),
                }
            }
            _ => return Err(bad()),
        }
    }
    let mut nodes = Vec::with_capacity(raw.len());
    for (id, hs, ns, ws, tc) in raw {
        let msg = format!("node '{}': empty", id.as_str());
        let (mh, mn, ws) = (ne(hs, &msg)?, ne(ns, &msg)?, ne(ws, &msg)?);
        nodes.push(IntentSpec::new(id, mh, mn, ws, tc));
    }
    Ok(IntentChain::new(ne(nodes, "no intent nodes")?, edges))
}
/// Parse an intent document encoded as JSON (leading `{`) or `.intent` DSL.
pub fn parse_intent_document(bytes: &[u8]) -> Result<IntentChain, String> {
    let src = std::str::from_utf8(bytes).map_err(|err| err.to_string())?;
    if src.trim_start().starts_with('{') {
        return serde_json::from_str(src).map_err(|e| e.to_string());
    }
    parse_intent_dsl(src)
}
/// Verify node clarity, boundary disjointness, oracle anchoring, and cross-model tightness.
pub fn verify_intent_node(node: &IntentSpec, require_oracles: bool) -> Vec<IntentViolation> {
    verify_node(node, require_oracles, None)
}
fn verify_node(
    node: &IntentSpec,
    require_oracles: bool,
    producer: Option<&str>,
) -> Vec<IntentViolation> {
    let (id, mut out, mut seen, mut ce_ids) = (&node.id, Vec::new(), Set::new(), Set::new());
    node.witnesses.iter().for_each(|wt| {
        emit!(!seen.insert(wt.id().as_str()) => out, DuplicateWitnessId { node_id: id.clone(), witness_id: wt.id().clone() });
        if !wt.is_positive() { ce_ids.insert(wt.id().as_str()); }
        emit!(require_oracles && wt.oracle().is_none() => out, UnanchoredWitness { node_id: id.clone(), witness_id: wt.id().clone() });
        if let Some(WitnessOracle::Conservation { metric, .. }) = wt.oracle() {
            emit!(!valid_metric(metric.as_str()) => out, InvalidConservationMetric { node_id: id.clone(), witness_id: wt.id().clone(), metric: metric.clone() });
        }
    });
    emit!(!node.witnesses.iter().any(Witness::is_positive) => out, MissingPositiveWitness { node_id: id.clone() });
    emit!(ce_ids.is_empty() => out, MissingCounterexampleWitness { node_id: id.clone() });
    let holds: Set<_> = node
        .must_hold
        .iter()
        .map(|x| norm_text(x.as_str()))
        .collect();
    node.must_not.iter().for_each(|mn| emit!(holds.contains(&norm_text(mn.as_str())) => out, BoundaryOverlap { node_id: id.clone(), claim: mn.clone() }));
    for tc in &node.tightness_checks {
        let actors_same =
            model_family(tc.author_id.as_str()) == model_family(tc.reviewer_id.as_str());
        let producer_review =
            producer.is_some_and(|p| model_family(tc.reviewer_id.as_str()) == model_family(p));
        emit!(actors_same => out, SelfReviewedTightness { node_id: id.clone(), actor_id: tc.author_id.clone() });
        emit!(producer_review => out, SelfReviewedTightness { node_id: id.clone(), actor_id: tc.reviewer_id.clone() });
        tc.surviving_exploits.iter().for_each(|ex| emit!(!ce_ids.contains(ex.as_str()) => out, UnclosedExploit { node_id: id.clone(), exploit_id: ex.clone() }));
    }
    out
}
/// Verify monotone `must_not` inheritance, witness sufficiency/oracle preservation, and child necessity.
pub fn verify_refinement_edge(edge: &RefinementEdge, nodes: &Nodes<'_>) -> Vec<IntentViolation> {
    let (pid, mut out, mut cset, mut res) = (&edge.parent_id, Vec::new(), Set::new(), Vec::new());
    let parent = nodes.get(pid.as_str()).copied();
    emit!(parent.is_none() => out, MissingNode { node_id: pid.clone() });
    for cid in edge.child_ids.iter() {
        if cid == pid {
            emit!(out => SelfRefinement { node_id: cid.clone() });
        } else if !cset.insert(cid.as_str()) {
            emit!(out => DuplicateChild { parent_id: pid.clone(), child_id: cid.clone() });
        } else if let Some(&ch) = nodes.get(cid.as_str()) {
            res.push(ch);
        } else {
            emit!(out => MissingNode { node_id: cid.clone() });
        }
    }
    let Some(parent) = parent else {
        return out;
    };
    let known: Set<_> = parent.witnesses.iter().map(|w| w.id().as_str()).collect();
    for wid in edge.witness_map.keys() {
        emit!(!known.contains(wid.as_str()) => out, UnknownCoverWitness { parent_id: pid.clone(), witness_id: wid.clone() });
    }
    let mut covered = Set::new();
    for pw in parent.witnesses.iter() {
        let Some(targets) = edge.witness_map.get(pw.id()) else {
            emit!(out => ParentWitnessUncovered { parent_id: pid.clone(), witness_id: pw.id().clone() });
            continue;
        };
        for cid in targets.iter() {
            if !cset.contains(cid.as_str()) {
                emit!(out => MissingNode { node_id: cid.clone() });
                continue;
            }
            covered.insert(cid.as_str());
            let Some(&ch) = nodes.get(cid.as_str()) else {
                continue;
            };
            let Some(cw) = find_w(ch, pw) else {
                emit!(out => ChildMissingMappedWitness { parent_id: pid.clone(), child_id: cid.clone(), witness_id: pw.id().clone() });
                continue;
            };
            let oracle_ok = match (pw.oracle(), cw.oracle()) {
                (
                    Some(WitnessOracle::Conservation {
                        metric: pm,
                        max_violation: pv,
                    }),
                    Some(WitnessOracle::Conservation {
                        metric: cm,
                        max_violation: cv,
                    }),
                ) => pm == cm && cv <= pv,
                (Some(po), co) => co == Some(po),
                (None, _) => true,
            };
            emit!(!oracle_ok => out, WitnessOracleDowngraded { parent_id: pid.clone(), child_id: cid.clone(), witness_id: pw.id().clone() });
            emit!(norm_text(cw.claim().as_str()) != norm_text(pw.claim().as_str()) => out, WitnessClaimDrifted { parent_id: pid.clone(), child_id: cid.clone(), witness_id: pw.id().clone() });
        }
    }
    let mut holds = Vec::with_capacity(res.len());
    for &ch in &res {
        emit!(!covered.contains(ch.id.as_str()) => out, OrphanChildNode { parent_id: pid.clone(), child_id: ch.id.clone() });
        let cmn: Set<_> = ch.must_not.iter().map(|x| norm_text(x.as_str())).collect();
        parent.must_not.iter().for_each(|mn| emit!(!cmn.contains(&norm_text(mn.as_str())) => out, ParentMustNotDropped { parent_id: pid.clone(), child_id: ch.id.clone(), must_not: mn.clone() }));
        holds.push(
            ch.must_hold
                .iter()
                .map(|x| norm_text(x.as_str()))
                .collect::<Set<_>>(),
        );
    }
    let union: Set<_> = holds.iter().flatten().cloned().collect();
    for mh in parent.must_hold.iter() {
        emit!(!union.contains(&norm_text(mh.as_str())) => out, ParentMustHoldUncovered { parent_id: pid.clone(), must_hold: mh.clone() });
    }
    for i in 0..res.len() {
        for j in (i + 1)..res.len() {
            emit!(holds[i] == holds[j] => out, SiblingSemanticDuplicate { parent_id: pid.clone(), left_child: res[i].id.clone(), right_child: res[j].id.clone() });
        }
    }
    out
}
/// Verify an entire [`IntentChain`] (unique IDs, DAG acyclicity, node clarity, and edge refinement).
pub fn verify_intent_chain(chain: &IntentChain, leaf_oracles: bool) -> ChainRes {
    let (mut out, mut nodes, mut adj) = (Vec::new(), Nodes::new(), Map::new());
    chain.nodes.iter().for_each(|nd| emit!(nodes.insert(nd.id.as_str(), nd).is_some() => out, DuplicateNodeId { node_id: nd.id.clone() }));
    for ed in &chain.edges {
        adj.entry(&ed.parent_id)
            .or_insert_with(Vec::new)
            .extend(ed.child_ids.iter());
    }
    for cyc in find_cycles(&adj) {
        emit!(out => RefinementCycle { node_id: cyc.clone() });
    }
    if chain.nodes.len() > 1 && !chain.edges.is_empty() {
        let linked: Set<_> = chain
            .edges
            .iter()
            .flat_map(|ed| {
                std::iter::once(ed.parent_id.as_str()).chain(ed.child_ids.iter().map(Text::as_str))
            })
            .collect();
        for nd in chain.nodes.iter() {
            emit!(!linked.contains(nd.id.as_str()) => out, DisconnectedNode { node_id: nd.id.clone() });
        }
    }
    for nd in chain.nodes.iter() {
        let leaf = leaf_oracles && !adj.contains_key(&nd.id);
        out.extend(verify_intent_node(nd, leaf));
    }
    for ed in &chain.edges {
        out.extend(verify_refinement_edge(ed, &nodes));
    }
    if !out.is_empty() {
        return Err(out);
    }
    let (nn, ne) = (chain.nodes.len(), chain.edges.len());
    match digest_canonical(chain) {
        Ok(dig) => Ok(IntentReceipt::new(nn, ne, dig)),
        Err(err) => {
            emit!(out => ReceiptEncoding { reason: err.to_string() });
            Err(out)
        }
    }
}
pub(super) fn verify_link_intent(
    index: usize,
    ctr: &TaskContract,
    producer: &Text<200>,
    out: &mut CVs,
) {
    use {Acceptance as A, WitnessOracle as O};
    let Some(spec) = &ctr.intent else {
        return;
    };
    let (mut ivs, acc) = (
        verify_node(spec, true, Some(producer.as_str())),
        &ctr.acceptance,
    );
    for wt in spec.witnesses.iter() {
        let miss = match wt.oracle() {
            Some(O::Check { name }) => !acc.contains(&A::Check { name: name.clone() }),
            Some(O::Test { name }) => !acc.contains(&A::Test { name: name.clone() }),
            Some(O::Scenario { name }) => !acc.contains(&A::Scenario { name: name.clone() }),
            Some(O::Conservation { .. }) => acc.iter().all(|a| matches!(a, A::Review {})),
            _ => false,
        };
        emit!(miss => ivs, WitnessAcceptanceUnmatched { node_id: spec.id.clone(), witness_id: wt.id().clone(), oracle: wt.oracle().cloned().expect("oracle") });
    }
    for violation in ivs {
        out.push(ChainViolation::IntentViolation { index, violation });
    }
}
pub(super) fn verify_split_intent(parent: Sha256, sp: &IntentSpec, res: &Links<'_>, out: &mut CVs) {
    let (mut ivs, mut cs) = (verify_intent_node(sp, true), Vec::new());
    for &(_, ch) in res {
        if let Some(s) = &ch.intent {
            ivs.extend(verify_intent_node(s, true));
            cs.push(s);
        } else {
            emit!(ivs => MissingChildIntent { parent_id: sp.id.clone(), child_task: ch.task });
        }
    }
    if let Ok(cids) = NonEmpty::new(cs.iter().map(|ch| ch.id.clone()).collect()) {
        let mut nodes = Nodes::from([(sp.id.as_str(), sp)]);
        for &ch in &cs {
            nodes.entry(ch.id.as_str()).or_insert(ch);
        }
        let mut wm = Map::new();
        for pw in sp.witnesses.iter() {
            let pick = |ch: &&IntentSpec| find_w(ch, pw).map(|_| ch.id.clone());
            if let Ok(m) = NonEmpty::new(cs.iter().filter_map(pick).collect()) {
                wm.insert(pw.id().clone(), m);
            }
        }
        let edge = RefinementEdge::new(sp.id.clone(), cids, wm);
        ivs.extend(verify_refinement_edge(&edge, &nodes));
    }
    for violation in ivs {
        out.push(ChainViolation::SplitIntentViolation { parent, violation });
    }
}
