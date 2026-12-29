//! Unified intent specification DSL, node clarity rules, and refinement proofs.
use super::chain::{ChainViolation, canonical_principal, find_cycles};
use super::contract::{Acceptance, TaskContract};
use super::digest::Sha256;
use super::text::{NonEmpty, Text};
use super::wire::{Canonical, digest_canonical};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap as Map, BTreeSet as Set};
use std::fmt::Write as _;

macro_rules! doc_structs { ($($(#[$m:meta])* $n:ident { $($(#[$fm:meta])* $f:ident : $t:ty),* $(,)? };)*) => { $($(#[$m])* #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(deny_unknown_fields)] pub struct $n { $(#[doc = stringify!($f)] $(#[$fm])* pub $f: $t,)* } impl $n { fn new($($f: $t),*) -> Self { Self { $($f),* } } })* }; }
macro_rules! doc_enums { ($($(#[$m:meta])* $tag:literal $n:ident { $($v:ident { $($(#[$fm:meta])* $f:ident : $t:ty),* $(,)? }),* $(,)? };)*) => { $($(#[$m])* #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(tag = $tag, rename_all = "snake_case", deny_unknown_fields)] pub enum $n { $(#[doc = stringify!($v)] $v { $(#[doc = stringify!($f)] $(#[$fm])* $f: $t,)* },)* })* }; }
macro_rules! emit { ($out:expr => $v:ident { $($f:ident : $val:expr),* $(,)? }) => { $out.push(IntentViolation::$v { $($f: $val),* }) }; ($c:expr => $out:expr, $v:ident { $($f:ident : $val:expr),* $(,)? }) => { if $c { $out.push(IntentViolation::$v { $($f: $val),* }); } }; }
doc_enums! {
    #[doc = "Machine-checkable oracle anchoring a [`Witness`]."] #[derive(Hash)] "kind" WitnessOracle { Check { name: Text<200> }, Test { name: Text<200> }, Scenario { name: Text<200> }, Conservation { metric: Text<120>, max_violation: u64 } };
    #[doc = "Falsifiable witness pinning the positive or negative boundary of an [`IntentSpec`]."] "polarity" Witness { Positive { id: Text<64>, claim: Text<400>, #[serde(default, skip_serializing_if = "Option::is_none")] oracle: Option<WitnessOracle> }, Counterexample { id: Text<64>, claim: Text<400>, #[serde(default, skip_serializing_if = "Option::is_none")] oracle: Option<WitnessOracle> } };
    #[doc = "Independent cross-model tightness audit kind."] #[derive(Copy)] "kind" TightnessCheckKind { AdversarialSpecGaming {}, BlindRoundTrip {} };
    #[doc = "Closed set of mechanical intent clarity and refinement violations."] "type" IntentViolation { DuplicateNodeId { node_id: Text<120> }, MissingPositiveWitness { node_id: Text<120> }, MissingCounterexampleWitness { node_id: Text<120> }, DuplicateWitnessId { node_id: Text<120>, witness_id: Text<64> }, EmptyNormalizedClause { node_id: Text<120>, field: Text<32>, raw: Text<400> }, DuplicateClause { node_id: Text<120>, field: Text<32>, clause: Text<400> }, ContradictoryWitnessClaim { node_id: Text<120>, positive_id: Text<64>, counterexample_id: Text<64>, claim: Text<400> }, DuplicateConservationMetric { node_id: Text<120>, metric: Text<120> }, BoundaryOverlap { node_id: Text<120>, claim: Text<400> }, UnanchoredWitness { node_id: Text<120>, witness_id: Text<64> }, InvalidConservationMetric { node_id: Text<120>, witness_id: Text<64>, metric: Text<120> }, SelfReviewedTightness { node_id: Text<120>, actor_id: Text<120> }, UnclosedExploit { node_id: Text<120>, exploit_id: Text<64> }, MissingNode { node_id: Text<120> }, DuplicateChild { parent_id: Text<120>, child_id: Text<120> }, DuplicateRefinementEdge { parent_id: Text<120> }, SelfRefinement { node_id: Text<120> }, ParentMustNotDropped { parent_id: Text<120>, child_id: Text<120>, must_not: Text<400> }, ParentMustHoldUncovered { parent_id: Text<120>, must_hold: Text<400> }, ParentWitnessUncovered { parent_id: Text<120>, witness_id: Text<64> }, UnknownCoverWitness { parent_id: Text<120>, witness_id: Text<64> }, ChildMissingMappedWitness { parent_id: Text<120>, child_id: Text<120>, witness_id: Text<64> }, WitnessClaimDrifted { parent_id: Text<120>, child_id: Text<120>, witness_id: Text<64> }, WitnessOracleDowngraded { parent_id: Text<120>, child_id: Text<120>, witness_id: Text<64> }, OrphanChildNode { parent_id: Text<120>, child_id: Text<120> }, SiblingSemanticDuplicate { parent_id: Text<120>, left_child: Text<120>, right_child: Text<120> }, RefinementCycle { node_id: Text<120> }, DisconnectedNode { node_id: Text<120> }, WitnessAcceptanceUnmatched { node_id: Text<120>, witness_id: Text<64>, oracle: WitnessOracle }, ReceiptEncoding { reason: String }, StructuralLimit { scope: String, count: usize, limit: usize } };
}
doc_structs! {
    #[doc = "Cross-model tightness audit record on an [`IntentSpec`]."] TightnessCheck { kind: TightnessCheckKind, author_id: Text<120>, reviewer_id: Text<120>, #[serde(default, skip_serializing_if = "Vec::is_empty")] surviving_exploits: Vec<Text<64>> };
    #[doc = "Structured intent node with observable goals, explicit boundaries, and witnesses."] IntentSpec { id: Text<120>, must_hold: NonEmpty<Vec<Text<400>>>, must_not: NonEmpty<Vec<Text<400>>>, witnesses: NonEmpty<Vec<Witness>>, #[serde(default, skip_serializing_if = "Vec::is_empty")] tightness_checks: Vec<TightnessCheck> };
    #[doc = "Refinement edge decomposing a parent intent node into child nodes."] RefinementEdge { parent_id: Text<120>, child_ids: NonEmpty<Vec<Text<120>>>, witness_map: Map<Text<64>, NonEmpty<Vec<Text<120>>>> };
    #[doc = "Complete intent DAG combining nodes and refinement edges."] IntentChain { nodes: NonEmpty<Vec<IntentSpec>>, #[serde(default, skip_serializing_if = "Vec::is_empty")] edges: Vec<RefinementEdge> };
    #[doc = "Deterministic receipt emitted when an [`IntentChain`] passes verification."] IntentReceipt { node_count: usize, edge_count: usize, chain_digest: Sha256 };
    #[doc = "Observed conservation violation against an [`IntentChain`] witness."] IntentDrift { node_id: Text<120>, witness_id: Text<64>, metric: Text<120>, observed: u64, max_violation: u64, claim: Text<400> };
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
type ChainRes = Result<IntentReceipt, Vec<IntentViolation>>;
type CVs = Vec<ChainViolation>;
const MAX_CHAIN_NODES: usize = 1024;
const MAX_EDGE_CHILDREN: usize = 1024;
const MAX_EDGES: usize = 1024;
const MAX_CLAUSES: usize = 256;
const MAX_TOTAL_CLAUSES: usize = 16_384;
const MAX_WITNESSES: usize = 512;
const MAX_TIGHTNESS: usize = 64;
const MAX_COVER_KEYS: usize = 1024;
const MAX_COVER_TARGETS: usize = 1024;
const MAX_COVER_TARGETS_TOTAL: usize = 8192;
const MAX_VIOLATIONS: usize = 1024;
const MAX_DSL_BYTES: usize = 1 << 20;
const MAX_DSL_LINES: usize = 16_384;
const MAX_DSL_LINE_BYTES: usize = 8192;
const MAX_DSL_TOKENS: usize = 65_536;
#[inline]
fn norm_text_unicode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    let mut has_capital_sigma = false;
    for ch in raw.chars() {
        if matches!(ch, '.' | ',' | ';' | ':' | '!' | '?') {
            continue;
        }
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        if ch == 'Σ' {
            has_capital_sigma = true;
            out.push(ch);
        } else {
            out.extend(ch.to_lowercase());
        }
    }
    if has_capital_sigma {
        // Final-sigma context depends on the next character of the whole string.
        out.to_lowercase()
    } else {
        out
    }
}
#[inline]
fn norm_text_append(raw: &str, out: &mut String) {
    if raw.is_ascii() {
        let start = out.len();
        let mut pending_space = false;
        for &b in raw.as_bytes() {
            if matches!(b, b'.' | b',' | b';' | b':' | b'!' | b'?') {
                continue;
            }
            if matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
                if out.len() > start {
                    pending_space = true;
                }
                continue;
            }
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(b.to_ascii_lowercase() as char);
        }
    } else {
        out.push_str(&norm_text_unicode(raw));
    }
}
#[inline]
pub(super) fn norm_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    norm_text_append(raw, &mut out);
    out
}
#[inline]
fn vacuous_norm(norm: &str) -> bool {
    if norm.is_ascii() {
        !norm.bytes().any(|b| b.is_ascii_alphanumeric())
    } else {
        !norm.chars().any(char::is_alphanumeric)
    }
}
fn valid_metric(raw: &str) -> bool {
    !raw.is_empty()
        && raw.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}
fn model_family_base(tok: &str) -> Option<&'static str> {
    const FAMILIES: [&str; 15] = [
        "claude", "gpt", "gemini", "deepseek", "seed", "qwen", "llama", "o1", "o3", "o4", "grok",
        "kimi", "glm", "phi", "command",
    ];
    const ALIASES: [(&str, &str); 10] = [
        ("mistral", "mistral"),
        ("mixtral", "mistral"),
        ("codestral", "mistral"),
        ("chatgpt", "gpt"),
        ("sonnet", "claude"),
        ("opus", "claude"),
        ("haiku", "claude"),
        ("nova", "nova"),
        ("openai", "gpt"),
        ("anthropic", "claude"),
    ];
    let with_version = |name: &str| {
        tok == name
            || tok
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with(|ch: char| ch.is_ascii_digit()))
    };
    if let Some(family) = FAMILIES.iter().find(|family| with_version(family)) {
        return Some(*family);
    }
    ALIASES
        .iter()
        .find(|(name, _)| with_version(name))
        .map(|(_, family)| *family)
}
pub(super) fn model_family(raw: &str) -> String {
    fn tokens(part: &str) -> impl Iterator<Item = &str> {
        part.split(|ch: char| !ch.is_ascii_alphanumeric())
            .filter(|tok| !tok.is_empty())
    }
    let canonical = canonical_principal(raw);
    // Provider prefixes (`anthropic/claude-sonnet-4-5`, `google/gemini-4-high`) name
    // how a model is served, not its family: scan `/`-segments right-to-left so the
    // rightmost model segment wins while trailing route tags (e.g. `/latest`) still match.
    if let Some(family) = canonical
        .rsplit('/')
        .find_map(|part| tokens(part).find_map(model_family_base))
    {
        return family.to_string();
    }
    let model_part = canonical
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or(&canonical);
    let toks: Vec<&str> = tokens(model_part).collect();
    if toks.is_empty() {
        return String::new();
    }
    let is_version = |tok: &str| {
        let stripped = tok.strip_prefix('v').unwrap_or(tok);
        !stripped.is_empty() && stripped.bytes().all(|b| b.is_ascii_digit())
    };
    let is_effort = |tok: &str| {
        matches!(
            tok,
            "minimal"
                | "low"
                | "medium"
                | "high"
                | "max"
                | "xhigh"
                | "none"
                | "thinking"
                | "reasoning"
                | "reason"
                | "extended"
                | "fast"
                | "latest"
                | "preview"
                | "beta"
                | "instruct"
                | "it"
                | "turbo"
                | "flash"
                | "pro"
                | "mini"
                | "nano"
                | "small"
                | "large"
        )
    };
    let is_size_or_rev = |tok: &str| {
        let bytes = tok.as_bytes();
        if let Some((&last, prefix)) = bytes.split_last()
            && matches!(last, b'b' | b'k' | b'm')
            && !prefix.is_empty()
            && prefix.iter().all(u8::is_ascii_digit)
        {
            return true;
        }
        if let Some(rest) = tok.strip_prefix("rev")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
        matches!(
            tok,
            "lite" | "micro" | "premier" | "ultra" | "air" | "base" | "chat"
        )
    };
    let mut end = toks.len();
    while end > 1
        && (is_version(toks[end - 1]) || is_effort(toks[end - 1]) || is_size_or_rev(toks[end - 1]))
    {
        end -= 1;
    }
    toks[..end].join("-")
}
fn recognized_families(raw: &str) -> Set<&'static str> {
    let canonical = canonical_principal(raw);
    canonical
        .split('/')
        .flat_map(|part| {
            part.split(|ch: char| !ch.is_ascii_alphanumeric())
                .filter(|tok| !tok.is_empty())
        })
        .filter_map(model_family_base)
        .collect()
}
/// Whether two principal or model identifiers belong to the same model family.
pub fn same_model_family(a: &str, b: &str) -> bool {
    let (ra, rb) = (recognized_families(a), recognized_families(b));
    if !ra.is_empty() && !rb.is_empty() {
        return !ra.is_disjoint(&rb);
    }
    let (fa, fb) = (model_family(a), model_family(b));
    if fa.is_empty() || fb.is_empty() {
        canonical_principal(a) == canonical_principal(b)
    } else {
        fa == fb
    }
}
/// Whether `raw` is a trimmed printable identity with a parseable model family.
#[rustfmt::skip]
pub(super) fn parseable_identity(raw: &str) -> bool {
    !raw.is_empty() && raw == raw.trim() && raw.bytes().all(|b| b == b' ' || b.is_ascii_graphic()) && !model_family(raw).is_empty()
}
#[rustfmt::skip]
fn over_budget(out: &mut Vec<IntentViolation>) -> bool {
    if out.len() < MAX_VIOLATIONS { return false; }
    out.truncate(MAX_VIOLATIONS);
    out.push(IntentViolation::StructuralLimit { scope: "violations".into(), count: MAX_VIOLATIONS + 1, limit: MAX_VIOLATIONS });
    true
}
fn ne<T>(items: Vec<T>, msg: &str) -> Result<NonEmpty<Vec<T>>, String> {
    NonEmpty::new(items).map_err(|_| msg.to_string())
}
fn txt<const N: usize>(raw: &str, ln: usize) -> Result<Text<N>, String> {
    Text::new(raw.trim()).map_err(|err| format!("line {ln}: {err}"))
}
#[rustfmt::skip]
fn csv_cap<const N: usize>(raw: &str, ln: usize, limit: usize, scope: &str) -> Result<NonEmpty<Vec<Text<N>>>, String> {
    let mut items = Vec::new();
    for part in raw.split(',') {
        if items.len() >= limit { return Err(format!("line {ln}: {scope} limit {limit} exceeded")); }
        items.push(txt(part, ln)?);
    }
    ne(items, &format!("line {ln}: empty"))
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
    let mut seen_ex = false;
    for tok in parts {
        match tok.split_once('=') {
            Some(("author", val)) if au.is_none() => au = Some(txt(val, ln)?),
            Some(("reviewer", val)) if rv.is_none() => rv = Some(txt(val, ln)?),
            Some(("exploits", val)) if !seen_ex => {
                seen_ex = true;
                if !val.is_empty() {
                    ex = csv_cap::<64>(val, ln, MAX_WITNESSES, "exploits")?.into_inner();
                }
            }
            _ => return Err(bad()),
        }
    }
    let (au, rv) = (au.ok_or_else(bad)?, rv.ok_or_else(bad)?);
    Ok(TightnessCheck::new(kind, au, rv, ex))
}
struct RawNode {
    id: Text<120>,
    holds: Vec<Text<400>>,
    nots: Vec<Text<400>>,
    not_norm: Option<Set<String>>,
    wits: Vec<Witness>,
    tightness: Vec<TightnessCheck>,
}
/// Parse the human/LLM-friendly `.intent` DSL into an [`IntentChain`].
#[rustfmt::skip]
pub fn parse_intent_dsl(src: &str) -> Result<IntentChain, String> {
    if src.len() > MAX_DSL_BYTES { return Err(format!("intent DSL exceeds {MAX_DSL_BYTES} bytes")); }
    let (mut raw, mut index, mut edges, mut edge_parents, mut in_edge, mut tokens, mut total_clauses) = (Vec::new(), Map::new(), Vec::new(), Set::new(), false, 0usize, 0usize);
    for (idx, line) in src.lines().enumerate() {
        let ln = idx + 1;
        if ln > MAX_DSL_LINES { return Err(format!("intent DSL exceeds {MAX_DSL_LINES} lines")); }
        if line.len() > MAX_DSL_LINE_BYTES { return Err(format!("line {ln}: exceeds {MAX_DSL_LINE_BYTES} bytes")); }
        tokens += line.split_whitespace().count();
        if tokens > MAX_DSL_TOKENS { return Err(format!("intent DSL exceeds {MAX_DSL_TOKENS} tokens")); }
        let line = line.trim();
        let bad = || format!("line {ln}: syntax");
        if line.is_empty() || line.starts_with('#') { continue; }
        let (kw, arg) = match line.split_once(':') {
            Some((k, v)) if matches!(k.trim(), "must_hold" | "must_not") => (k.trim(), v),
            _ => line.split_once(char::is_whitespace).ok_or_else(bad)?,
        };
        match (in_edge, kw) {
            (_, "node") if !arg.trim().contains(char::is_whitespace) => {
                if raw.len() >= MAX_CHAIN_NODES { return Err(format!("line {ln}: node limit {MAX_CHAIN_NODES} exceeded")); }
                let id = txt(arg, ln)?;
                index.entry(id.as_str().to_owned()).or_insert(raw.len());
                raw.push(RawNode { id, holds: Vec::new(), nots: Vec::new(), not_norm: None, wits: Vec::new(), tightness: Vec::new() });
                in_edge = false;
            }
            (_, "refine") => {
                if edges.len() >= MAX_EDGES { return Err(format!("line {ln}: refine edge limit {MAX_EDGES} exceeded")); }
                let (pid, cs) = arg.split_once("->").ok_or_else(bad)?;
                let pid = txt(pid, ln)?;
                if !edge_parents.insert(pid.as_str().to_owned()) { return Err(format!("line {ln}: duplicate refine")); }
                let children = csv_cap::<120>(cs, ln, MAX_EDGE_CHILDREN, "children")?;
                edges.push(RefinementEdge::new(pid, children, Map::new()));
                in_edge = true;
            }
            (true, "cover") => {
                let (wid, cs) = arg.split_once("->").ok_or_else(bad)?;
                let map = &mut edges.last_mut().expect("edge").witness_map;
                if map.len() >= MAX_COVER_KEYS { return Err(format!("line {ln}: cover limit {MAX_COVER_KEYS} exceeded")); }
                let wid = txt::<64>(wid, ln)?;
                let raw_targets = csv_cap::<120>(cs, ln, MAX_COVER_TARGETS, "cover targets")?;
                let mut seen = Set::new();
                let targets: Vec<Text<120>> = raw_targets.into_inner().into_iter().filter(|t| seen.insert(t.as_str().to_owned())).collect();
                let targets = ne(targets, &format!("line {ln}: empty"))?;
                map.insert(wid, targets).is_none().then_some(()).ok_or_else(bad)?;
            }
            (false, "inherit") => {
                let pid = txt::<120>(arg, ln)?;
                let idx = *index.get(pid.as_str()).ok_or_else(bad)?;
                let inherited = raw[idx].nots.clone();
                let nd = raw.last_mut().ok_or_else(bad)?;
                let RawNode { nots, not_norm, .. } = nd;
                let norms = not_norm.get_or_insert_with(|| nots.iter().map(|c| norm_text(c.as_str())).collect());
                for mn in inherited {
                    if norms.insert(norm_text(mn.as_str())) {
                        if nots.len() >= MAX_CLAUSES { return Err(format!("line {ln}: must_not limit {MAX_CLAUSES} exceeded")); }
                        total_clauses += 1;
                        if total_clauses > MAX_TOTAL_CLAUSES { return Err(format!("line {ln}: total clause limit {MAX_TOTAL_CLAUSES} exceeded")); }
                        nots.push(mn);
                    }
                }
            }
            (false, _) => {
                let nd = raw.last_mut().ok_or_else(bad)?;
                match kw {
                    "must_hold" => {
                        if nd.holds.len() >= MAX_CLAUSES { return Err(format!("line {ln}: must_hold limit {MAX_CLAUSES} exceeded")); }
                        total_clauses += 1;
                        if total_clauses > MAX_TOTAL_CLAUSES { return Err(format!("line {ln}: total clause limit {MAX_TOTAL_CLAUSES} exceeded")); }
                        nd.holds.push(txt(arg, ln)?);
                    }
                    "must_not" => {
                        if nd.nots.len() >= MAX_CLAUSES { return Err(format!("line {ln}: must_not limit {MAX_CLAUSES} exceeded")); }
                        total_clauses += 1;
                        if total_clauses > MAX_TOTAL_CLAUSES { return Err(format!("line {ln}: total clause limit {MAX_TOTAL_CLAUSES} exceeded")); }
                        let clause: Text<400> = txt(arg, ln)?;
                        if let Some(norms) = nd.not_norm.as_mut() {
                            norms.insert(norm_text(clause.as_str()));
                        }
                        nd.nots.push(clause);
                    }
                    "positive" | "counterexample" => {
                        if nd.wits.len() >= MAX_WITNESSES { return Err(format!("line {ln}: witness limit {MAX_WITNESSES} exceeded")); }
                        nd.wits.push(parse_witness(arg, kw == "positive", ln)?);
                    }
                    "tightness" => {
                        if nd.tightness.len() >= MAX_TIGHTNESS { return Err(format!("line {ln}: tightness limit {MAX_TIGHTNESS} exceeded")); }
                        nd.tightness.push(parse_tightness(arg, ln)?);
                    }
                    _ => return Err(bad()),
                }
            }
            _ => return Err(bad()),
        }
    }
    let mut nodes = Vec::with_capacity(raw.len());
    for nd in raw {
        let msg = format!("node '{}': empty", nd.id.as_str());
        let (mh, mn, ws) = (ne(nd.holds, &msg)?, ne(nd.nots, &msg)?, ne(nd.wits, &msg)?);
        nodes.push(IntentSpec::new(nd.id, mh, mn, ws, nd.tightness));
    }
    Ok(IntentChain::new(ne(nodes, "no intent nodes")?, edges))
}
/// Parse an intent document encoded as JSON (leading `{`) or `.intent` DSL.
pub fn parse_intent_document(bytes: &[u8]) -> Result<IntentChain, String> {
    if bytes.len() > MAX_DSL_BYTES {
        return Err(format!("intent document exceeds {MAX_DSL_BYTES} bytes"));
    }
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
#[rustfmt::skip]
fn clause_field(name: &str) -> Text<32> { Text::new(name).expect("static field") }
struct NodeNorms<'a> {
    node: &'a IntentSpec,
    norm: String,
    holds: Vec<(&'a Text<400>, (usize, usize))>,
    nots: Vec<(&'a Text<400>, (usize, usize))>,
    claims: Vec<(usize, usize)>,
}
impl<'a> NodeNorms<'a> {
    fn new(node: &'a IntentSpec) -> Self {
        let capacity = node
            .must_hold
            .iter()
            .fold(0usize, |acc, c| acc.saturating_add(c.as_str().len()))
            .saturating_add(
                node.must_not
                    .iter()
                    .fold(0usize, |acc, c| acc.saturating_add(c.as_str().len())),
            )
            .saturating_add(node.witnesses.iter().fold(0usize, |acc, w| {
                acc.saturating_add(w.claim().as_str().len())
            }));
        let mut norm = String::with_capacity(capacity);
        let mut holds = Vec::with_capacity(node.must_hold.len());
        for clause in node.must_hold.iter() {
            let start = norm.len();
            norm_text_append(clause.as_str(), &mut norm);
            holds.push((clause, (start, norm.len())));
        }
        let mut nots = Vec::with_capacity(node.must_not.len());
        for clause in node.must_not.iter() {
            let start = norm.len();
            norm_text_append(clause.as_str(), &mut norm);
            nots.push((clause, (start, norm.len())));
        }
        let mut claims = Vec::with_capacity(node.witnesses.len());
        for witness in node.witnesses.iter() {
            let start = norm.len();
            norm_text_append(witness.claim().as_str(), &mut norm);
            claims.push((start, norm.len()));
        }
        Self {
            node,
            norm,
            holds,
            nots,
            claims,
        }
    }
    fn slice(&self, range: (usize, usize)) -> &str {
        &self.norm[range.0..range.1]
    }
}
fn node_norms_bounded(node: &IntentSpec) -> bool {
    node.must_hold.len() <= MAX_CLAUSES
        && node.must_not.len() <= MAX_CLAUSES
        && node.witnesses.len() <= MAX_WITNESSES
}
#[rustfmt::skip]
fn unique_norm(clauses: &[Text<400>]) -> Vec<(&Text<400>, String)> {
    let mut seen = Set::new();
    clauses.iter().filter_map(|clause| { let norm = norm_text(clause.as_str()); seen.insert(norm.clone()).then_some((clause, norm)) }).collect()
}
#[derive(Default)]
struct ClaimState {
    positive: Option<usize>,
    counterexample: Option<usize>,
    reported: bool,
}
#[rustfmt::skip]
fn verify_node(node: &IntentSpec, require_oracles: bool, producer: Option<&str>) -> Vec<IntentViolation> {
    verify_node_norms(node, None, require_oracles, producer)
}
#[rustfmt::skip]
fn verify_node_norms<'a>(node: &'a IntentSpec, norms: Option<&NodeNorms<'a>>, require_oracles: bool, producer: Option<&str>) -> Vec<IntentViolation> {
    for (scope, count, limit) in [("must_hold", node.must_hold.len(), MAX_CLAUSES), ("must_not", node.must_not.len(), MAX_CLAUSES), ("witnesses", node.witnesses.len(), MAX_WITNESSES), ("tightness_checks", node.tightness_checks.len(), MAX_TIGHTNESS)] {
        if count > limit { return vec![IntentViolation::StructuralLimit { scope: scope.into(), count, limit }]; }
    }
    let owned;
    let norms = if let Some(n) = norms { n } else { owned = NodeNorms::new(node); &owned };
    let (id, mut out) = (&node.id, Vec::new());
    let (mut seen_ids, mut claim_states, mut seen_metrics): (Map<&str, u8>, Map<&str, ClaimState>, Set<&str>) = (Map::new(), Map::new(), Set::new());
    let (mut has_positive, mut has_counterexample) = (false, false);
    for (wi, wt) in node.witnesses.iter().enumerate() {
        let norm = norms.slice(norms.claims[wi]);
        emit!(vacuous_norm(norm) => out, EmptyNormalizedClause { node_id: id.clone(), field: clause_field("claim"), raw: wt.claim().clone() });
        let positive = wt.is_positive();
        let flag = if positive { 1u8 } else { 2u8 };
        let existed = { let slot = seen_ids.entry(wt.id().as_str()).or_insert(0); let existed = *slot != 0; *slot |= flag; existed };
        emit!(existed => out, DuplicateWitnessId { node_id: id.clone(), witness_id: wt.id().clone() });
        if positive { has_positive = true; } else { has_counterexample = true; }
        let state = claim_states.entry(norm).or_default();
        if positive {
            if let Some(ci) = state.counterexample && !state.reported {
                state.reported = true;
                emit!(out => ContradictoryWitnessClaim { node_id: id.clone(), positive_id: wt.id().clone(), counterexample_id: node.witnesses[ci].id().clone(), claim: wt.claim().clone() });
            }
            state.positive.get_or_insert(wi);
        } else {
            if let Some(pi) = state.positive && !state.reported {
                state.reported = true;
                emit!(out => ContradictoryWitnessClaim { node_id: id.clone(), positive_id: node.witnesses[pi].id().clone(), counterexample_id: wt.id().clone(), claim: wt.claim().clone() });
            }
            state.counterexample.get_or_insert(wi);
        }
        emit!(require_oracles && wt.oracle().is_none() => out, UnanchoredWitness { node_id: id.clone(), witness_id: wt.id().clone() });
        if let Some(WitnessOracle::Conservation { metric, .. }) = wt.oracle() {
            emit!(!valid_metric(metric.as_str()) => out, InvalidConservationMetric { node_id: id.clone(), witness_id: wt.id().clone(), metric: metric.clone() });
            emit!(!seen_metrics.insert(metric.as_str()) => out, DuplicateConservationMetric { node_id: id.clone(), metric: metric.clone() });
        }
        if over_budget(&mut out) { return out; }
    }
    emit!(!has_positive => out, MissingPositiveWitness { node_id: id.clone() });
    emit!(!has_counterexample => out, MissingCounterexampleWitness { node_id: id.clone() });
    let mut holds: Set<&str> = Set::new();
    for (clause, range) in &norms.holds {
        let norm = norms.slice(*range);
        emit!(vacuous_norm(norm) => out, EmptyNormalizedClause { node_id: id.clone(), field: clause_field("must_hold"), raw: (*clause).clone() });
        emit!(!holds.insert(norm) => out, DuplicateClause { node_id: id.clone(), field: clause_field("must_hold"), clause: (*clause).clone() });
        if over_budget(&mut out) { return out; }
    }
    let mut nots_seen: Set<&str> = Set::new();
    for (clause, range) in &norms.nots {
        let norm = norms.slice(*range);
        emit!(vacuous_norm(norm) => out, EmptyNormalizedClause { node_id: id.clone(), field: clause_field("must_not"), raw: (*clause).clone() });
        emit!(!nots_seen.insert(norm) => out, DuplicateClause { node_id: id.clone(), field: clause_field("must_not"), clause: (*clause).clone() });
        if over_budget(&mut out) { return out; }
    }
    for (mn, range) in &norms.nots {
        let norm = norms.slice(*range);
        emit!(holds.contains(norm) => out, BoundaryOverlap { node_id: id.clone(), claim: (*mn).clone() });
        if over_budget(&mut out) { return out; }
    }
    for tc in &node.tightness_checks {
        if tc.surviving_exploits.len() > MAX_WITNESSES { return vec![IntentViolation::StructuralLimit { scope: "exploits".into(), count: tc.surviving_exploits.len(), limit: MAX_WITNESSES }]; }
        let actors_same = same_model_family(tc.author_id.as_str(), tc.reviewer_id.as_str());
        let producer_review = producer.is_some_and(|p| same_model_family(tc.reviewer_id.as_str(), p));
        emit!(actors_same || !parseable_identity(tc.author_id.as_str()) => out, SelfReviewedTightness { node_id: id.clone(), actor_id: tc.author_id.clone() });
        emit!(producer_review || !parseable_identity(tc.reviewer_id.as_str()) => out, SelfReviewedTightness { node_id: id.clone(), actor_id: tc.reviewer_id.clone() });
        for ex in &tc.surviving_exploits {
            emit!(seen_ids.get(ex.as_str()).is_none_or(|flags| flags & 2 == 0) => out, UnclosedExploit { node_id: id.clone(), exploit_id: ex.clone() });
            if over_budget(&mut out) { return out; }
        }
        if over_budget(&mut out) { return out; }
    }
    out
}
#[rustfmt::skip]
fn build_norms<'a>(nodes: &Nodes<'a>) -> Map<&'a str, NodeNorms<'a>> {
    let mut out = Map::new();
    for (&id, &node) in nodes {
        if node_norms_bounded(node) { out.insert(id, NodeNorms::new(node)); }
    }
    out
}
/// Verify monotone `must_not` inheritance, witness sufficiency/oracle preservation, and child necessity.
#[rustfmt::skip]
pub fn verify_refinement_edge(edge: &RefinementEdge, nodes: &Nodes<'_>) -> Vec<IntentViolation> {
    verify_refinement_edge_norms(edge, nodes, &build_norms(nodes))
}
#[rustfmt::skip]
fn verify_refinement_edge_norms<'a>(edge: &RefinementEdge, nodes: &Nodes<'a>, norms_by_id: &Map<&'a str, NodeNorms<'a>>) -> Vec<IntentViolation> {
    if edge.child_ids.len() > MAX_EDGE_CHILDREN { return vec![IntentViolation::StructuralLimit { scope: "children".into(), count: edge.child_ids.len(), limit: MAX_EDGE_CHILDREN }]; }
    if edge.witness_map.len() > MAX_COVER_KEYS { return vec![IntentViolation::StructuralLimit { scope: "cover_witnesses".into(), count: edge.witness_map.len(), limit: MAX_COVER_KEYS }]; }
    let max_targets = edge.witness_map.values().map(|v| v.len()).max().unwrap_or(0);
    if max_targets > MAX_COVER_TARGETS { return vec![IntentViolation::StructuralLimit { scope: "cover_targets".into(), count: max_targets, limit: MAX_COVER_TARGETS }]; }
    let total_targets: usize = edge.witness_map.values().map(|v| v.len()).sum();
    if total_targets > MAX_COVER_TARGETS_TOTAL { return vec![IntentViolation::StructuralLimit { scope: "cover_targets".into(), count: total_targets, limit: MAX_COVER_TARGETS_TOTAL }]; }
    let (pid, mut out, mut cset, mut res) = (&edge.parent_id, Vec::new(), Set::new(), Vec::new());
    let parent = nodes.get(pid.as_str()).copied();
    emit!(parent.is_none() => out, MissingNode { node_id: pid.clone() });
    for cid in edge.child_ids.iter() {
        if cid == pid { emit!(out => SelfRefinement { node_id: cid.clone() }); }
        else if !cset.insert(cid.as_str()) { emit!(out => DuplicateChild { parent_id: pid.clone(), child_id: cid.clone() }); }
        else if let Some(&ch) = nodes.get(cid.as_str()) { res.push(ch); }
        else { emit!(out => MissingNode { node_id: cid.clone() }); }
        if over_budget(&mut out) { return out; }
    }
    let Some(parent) = parent else { return out; };
    for (scope, count, limit) in [("must_hold", parent.must_hold.len(), MAX_CLAUSES), ("must_not", parent.must_not.len(), MAX_CLAUSES), ("witnesses", parent.witnesses.len(), MAX_WITNESSES), ("tightness_checks", parent.tightness_checks.len(), MAX_TIGHTNESS)] {
        if count > limit { return vec![IntentViolation::StructuralLimit { scope: scope.into(), count, limit }]; }
    }
    for &ch in &res {
        for (scope, count, limit) in [("must_hold", ch.must_hold.len(), MAX_CLAUSES), ("must_not", ch.must_not.len(), MAX_CLAUSES), ("witnesses", ch.witnesses.len(), MAX_WITNESSES)] {
            if count > limit { return vec![IntentViolation::StructuralLimit { scope: scope.into(), count, limit }]; }
        }
    }
    let pn = norms_by_id.get(pid.as_str()).expect("parent norms");
    let known: Set<_> = parent.witnesses.iter().map(|w| w.id().as_str()).collect();
    for wid in edge.witness_map.keys() { emit!(!known.contains(wid.as_str()) => out, UnknownCoverWitness { parent_id: pid.clone(), witness_id: wid.clone() }); }
    let mut covered = Set::new();
    let mut wit_idx: Map<&'a str, Map<(&'a str, bool), &'a Witness>> = Map::new();
    for (pi, pw) in parent.witnesses.iter().enumerate() {
        let Some(targets) = edge.witness_map.get(pw.id()) else {
            emit!(out => ParentWitnessUncovered { parent_id: pid.clone(), witness_id: pw.id().clone() });
            if over_budget(&mut out) { return out; }
            continue;
        };
        let mut seen_targets = Set::new();
        for cid in targets.iter() {
            if !seen_targets.insert(cid.as_str()) { continue; }
            if !cset.contains(cid.as_str()) {
                emit!(out => MissingNode { node_id: cid.clone() });
                if over_budget(&mut out) { return out; }
                continue;
            }
            covered.insert(cid.as_str());
            let Some(&ch) = nodes.get(cid.as_str()) else { continue; };
            let ch_norms = norms_by_id.get(cid.as_str()).expect("child norms");
            let idx = wit_idx.entry(ch.id.as_str()).or_insert_with(|| ch.witnesses.iter().map(|w| ((w.id().as_str(), w.is_positive()), w)).collect());
            let Some(&cw) = idx.get(&(pw.id().as_str(), pw.is_positive())) else {
                emit!(out => ChildMissingMappedWitness { parent_id: pid.clone(), child_id: cid.clone(), witness_id: pw.id().clone() });
                if over_budget(&mut out) { return out; }
                continue;
            };
            let oracle_ok = match (pw.oracle(), cw.oracle()) {
                (Some(WitnessOracle::Conservation { metric: pm, max_violation: pv }), Some(WitnessOracle::Conservation { metric: cm, max_violation: cv })) => pm == cm && cv <= pv,
                (Some(po), co) => co == Some(po),
                (None, _) => true,
            };
            emit!(!oracle_ok => out, WitnessOracleDowngraded { parent_id: pid.clone(), child_id: cid.clone(), witness_id: pw.id().clone() });
            let ci = ch.witnesses.iter().position(|w| std::ptr::eq(w, cw)).expect("witness index");
            emit!(ch_norms.slice(ch_norms.claims[ci]) != pn.slice(pn.claims[pi]) => out, WitnessClaimDrifted { parent_id: pid.clone(), child_id: cid.clone(), witness_id: pw.id().clone() });
            if over_budget(&mut out) { return out; }
        }
    }
    let parent_not = unique_norm(parent.must_not.as_slice());
    let parent_hold = unique_norm(parent.must_hold.as_slice());
    let mut seen_holds: Map<Set<&str>, usize> = Map::new();
    let mut union: Set<&str> = Set::new();
    for (idx, &ch) in res.iter().enumerate() {
        emit!(!covered.contains(ch.id.as_str()) => out, OrphanChildNode { parent_id: pid.clone(), child_id: ch.id.clone() });
        let ch_norms = norms_by_id.get(ch.id.as_str()).expect("child norms");
        let cmn: Set<&str> = ch_norms.nots.iter().map(|(_, range)| ch_norms.slice(*range)).collect();
        for (mn, norm) in &parent_not {
            emit!(!cmn.contains(norm.as_str()) => out, ParentMustNotDropped { parent_id: pid.clone(), child_id: ch.id.clone(), must_not: (*mn).clone() });
            if over_budget(&mut out) { return out; }
        }
        let hs: Set<&str> = ch_norms.holds.iter().map(|(_, range)| ch_norms.slice(*range)).collect();
        if let Some(&prev) = seen_holds.get(&hs) { emit!(out => SiblingSemanticDuplicate { parent_id: pid.clone(), left_child: res[prev].id.clone(), right_child: ch.id.clone() }); }
        else { seen_holds.insert(hs.clone(), idx); }
        union.extend(hs.iter().copied());
    }
    for (mh, norm) in &parent_hold {
        emit!(!union.contains(norm.as_str()) => out, ParentMustHoldUncovered { parent_id: pid.clone(), must_hold: (*mh).clone() });
        if over_budget(&mut out) { return out; }
    }
    out
}
/// Verify an entire [`IntentChain`] (unique IDs, DAG acyclicity, node clarity, and edge refinement).
#[rustfmt::skip]
pub fn verify_intent_chain(chain: &IntentChain, leaf_oracles: bool) -> ChainRes {
    if chain.nodes.len() > MAX_CHAIN_NODES { return Err(vec![IntentViolation::StructuralLimit { scope: "nodes".into(), count: chain.nodes.len(), limit: MAX_CHAIN_NODES }]); }
    if chain.edges.len() > MAX_EDGES { return Err(vec![IntentViolation::StructuralLimit { scope: "edges".into(), count: chain.edges.len(), limit: MAX_EDGES }]); }
    let total_clauses = chain.nodes.iter().fold(0usize, |acc, nd| acc.saturating_add(nd.must_hold.len()).saturating_add(nd.must_not.len()));
    if total_clauses > MAX_TOTAL_CLAUSES { return Err(vec![IntentViolation::StructuralLimit { scope: "clauses".into(), count: total_clauses, limit: MAX_TOTAL_CLAUSES }]); }
    let mut edge_parents = Set::new();
    for ed in &chain.edges {
        if !edge_parents.insert(ed.parent_id.as_str()) { return Err(vec![IntentViolation::DuplicateRefinementEdge { parent_id: ed.parent_id.clone() }]); }
    }
    let (mut out, mut nodes, mut adj) = (Vec::new(), Nodes::new(), Map::new());
    chain.nodes.iter().for_each(|nd| emit!(nodes.insert(nd.id.as_str(), nd).is_some() => out, DuplicateNodeId { node_id: nd.id.clone() }));
    for ed in &chain.edges { adj.entry(&ed.parent_id).or_insert_with(Vec::new).extend(ed.child_ids.iter()); }
    for cyc in find_cycles(&adj) { emit!(out => RefinementCycle { node_id: cyc.clone() }); }
    if chain.nodes.len() > 1 {
        let linked: Set<_> = chain.edges.iter().flat_map(|ed| std::iter::once(ed.parent_id.as_str()).chain(ed.child_ids.iter().map(Text::as_str))).collect();
        for nd in chain.nodes.iter() { emit!(!linked.contains(nd.id.as_str()) => out, DisconnectedNode { node_id: nd.id.clone() }); }
    }
    let norms = if chain.edges.is_empty() { Map::new() } else { build_norms(&nodes) };
    for nd in chain.nodes.iter() {
        let leaf = leaf_oracles && !adj.contains_key(&nd.id);
        let cached = norms.get(nd.id.as_str()).filter(|norms| std::ptr::eq(norms.node, nd));
        out.extend(verify_node_norms(nd, cached, leaf, None));
        if over_budget(&mut out) { return Err(out); }
    }
    for ed in &chain.edges {
        out.extend(verify_refinement_edge_norms(ed, &nodes, &norms));
        if over_budget(&mut out) { return Err(out); }
    }
    if !out.is_empty() { return Err(out); }
    let (nn, ne) = (chain.nodes.len(), chain.edges.len());
    match digest_canonical(chain) {
        Ok(dig) => Ok(IntentReceipt::new(nn, ne, dig)),
        Err(err) => { emit!(out => ReceiptEncoding { reason: err.to_string() }); Err(out) }
    }
}
fn flatten_ws(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if matches!(ch, '\n' | '\r' | '\t') {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

/// Format a single [`Witness`] in canonical `.intent` DSL syntax.
#[rustfmt::skip]
pub fn format_witness_dsl(witness: &Witness) -> String {
    let (kw, id, cl, or) = match witness {
        Witness::Positive { id, claim, oracle } => ("positive", id.as_str(), claim.as_str(), oracle),
        Witness::Counterexample { id, claim, oracle } => ("counterexample", id.as_str(), claim.as_str(), oracle),
    };
    let (id, cl) = (flatten_ws(id), flatten_ws(cl));
    let Some(or) = or else { return format!("{kw} {id}: {cl}"); };
    let spec = match or {
        WitnessOracle::Check { name } => format!("check:{}", flatten_ws(name.as_str())),
        WitnessOracle::Test { name } => format!("test:{}", flatten_ws(name.as_str())),
        WitnessOracle::Scenario { name } => format!("scenario:{}", flatten_ws(name.as_str())),
        WitnessOracle::Conservation { metric, max_violation: m } => format!("conservation:{}:{m}", flatten_ws(metric.as_str())),
    };
    format!("{kw} {id} oracle={spec}: {cl}")
}

#[rustfmt::skip]
fn clip_utf8(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes { return raw.to_string(); }
    match max_bytes.checked_sub('…'.len_utf8()) {
        Some(keep) => format!("{}…", &raw[..raw.floor_char_boundary(keep)]),
        None => raw[..raw.floor_char_boundary(max_bytes)].to_string(),
    }
}

/// Render a compact single-block intent summary safely truncated on a UTF-8 boundary.
#[rustfmt::skip]
pub fn render_worker_intent_brief(spec: &IntentSpec, max_bytes: usize) -> String {
    let join = |xs: &[Text<400>]| xs.iter().map(Text::as_str).collect::<Vec<_>>().join("; ");
    let wits: Vec<_> = spec.witnesses.iter().map(|w| match w.oracle() {
        Some(WitnessOracle::Check { name }) => format!("{}(check:{})", w.id().as_str(), name.as_str()),
        Some(WitnessOracle::Test { name }) => format!("{}(test:{})", w.id().as_str(), name.as_str()),
        Some(WitnessOracle::Scenario { name }) => format!("{}(scenario:{})", w.id().as_str(), name.as_str()),
        Some(WitnessOracle::Conservation { metric, max_violation: m }) => format!("{}(conservation:{}<={m})", w.id().as_str(), metric.as_str()),
        None => w.id().as_str().to_string(),
    }).collect();
    let flat = format!(
        "Intent {} | must_hold: {} | must_not: {} | witnesses: {}",
        spec.id.as_str(), join(&spec.must_hold), join(&spec.must_not), wits.join(", ")
    ).split_whitespace().collect::<Vec<_>>().join(" ");
    clip_utf8(&flat, max_bytes)
}

/// Render stripped `(blind_round_trip_prompt, adversarial_spec_gaming_prompt)` without `tightness_checks`.
#[rustfmt::skip]
pub fn render_adversarial_brief(spec: &IntentSpec) -> (String, String) {
    let mut blk = format!("node {}\n", flatten_ws(spec.id.as_str()));
    for s in spec.must_hold.iter() { let _ = writeln!(blk, "  must_hold: {}", flatten_ws(s.as_str())); }
    for s in spec.must_not.iter() { let _ = writeln!(blk, "  must_not: {}", flatten_ws(s.as_str())); }
    for w in spec.witnesses.iter() { let _ = writeln!(blk, "  {}", format_witness_dsl(w)); }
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
    (blind, gaming)
}

/// Evaluate every `Conservation` oracle on `chain` against observed `metrics`.
#[rustfmt::skip]
pub fn evaluate_conservation_witnesses(chain: &IntentChain, metrics: &Map<String, u64>) -> Vec<IntentDrift> {
    let mut out = Vec::new();
    for node in chain.nodes.iter() {
        for wt in node.witnesses.iter() {
            if let Some(WitnessOracle::Conservation { metric, max_violation }) = wt.oracle()
                && let Some(&observed) = metrics.get(metric.as_str())
                && observed > *max_violation
            {
                out.push(IntentDrift::new(node.id.clone(), wt.id().clone(), metric.clone(), observed, *max_violation, wt.claim().clone()));
            }
        }
    }
    out
}

const BENIGN_FAILURES: &str = "manual_cancel mission_dropped already_solved_on_base migration_cleanup delivery_reissued reassigned supervisor_cancel system_cancel";

/// Extract conservation metrics from a delivery outcome JSON report.
#[rustfmt::skip]
pub fn delivery_conservation_metrics(report: &serde_json::Value) -> Map<String, u64> {
    // The same slug addresses the report metric and its `fail_` witness (64 bytes).
    const MAX_SLUG: usize = 64 - "fail_".len();
    let sum = |v: &serde_json::Value| -> u64 { v.as_object().map_or(u64::MAX, |o| o.values().fold(0u64, |acc, n| acc.saturating_add(n.as_u64().unwrap_or(u64::MAX)))) };
    let ov = &report["overall"];
    let unclassified = if report["mission_id"].is_null() {
        sum(&ov["events"]["unclassified"]).max(sum(&report["activity_window"]["events"]["unclassified"]))
    } else {
        sum(&ov["events"]["unclassified"])
    };
    let mut m = Map::from([
        ("wall_gap_ms".into(), ov["wall_gap_ms"].as_u64().unwrap_or(u64::MAX)),
        ("unclassified_events".into(), unclassified),
        ("ambiguous_actors".into(), ov["actors"]["ambiguous"].as_u64().unwrap_or(u64::MAX)),
    ]);
    for (k, v) in ov["failure_reasons"].as_object().into_iter().flatten() {
        let n = v.as_u64().unwrap_or(u64::MAX);
        if n > 0 && !BENIGN_FAILURES.split_whitespace().any(|b| b == k) {
            let mut slug: String = k.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') { c.to_ascii_lowercase() } else { '_' }).collect();
            if slug.len() > MAX_SLUG {
                let suffix = crate::node_proto::codec::hex(&Sha256::of(slug.as_bytes()).as_bytes()[..12]);
                slug.truncate(MAX_SLUG - 1 - suffix.len()); // sanitized ASCII
                slug.push('_');
                slug.push_str(&suffix);
            }
            let count = m.entry(format!("failure_{}", if slug.is_empty() { "unknown" } else { &slug })).or_default();
            *count = count.saturating_add(n);
        }
    }
    m
}

/// Built-in delivery conservation chain matching `spec/intent/delivery-conservation.intent`.
#[rustfmt::skip]
pub fn default_delivery_conservation_chain() -> IntentChain {
    fn t<const N: usize>(s: &str) -> Text<N> { Text::new(s).expect("const text") }
    let c = |id, m, cl| Witness::Counterexample { id: t(id), claim: t(cl), oracle: Some(WitnessOracle::Conservation { metric: t(m), max_violation: 0 }) };
    let ws = vec![
        Witness::Positive { id: t("p_delivery_outcome"), claim: t("Delivery outcome projection passes conservation and attribution tests"), oracle: Some(WitnessOracle::Test { name: t("delivery_outcome") }) },
        c("c_wall_gap_zero", "wall_gap_ms", "Wall-clock phase accounting must conserve with wall_gap_ms == 0"),
        c("c_unclassified_events", "unclassified_events", "Cohort and activity unclassified events must remain 0"),
        c("c_ambiguous_actors", "ambiguous_actors", "Ambiguous actor attributions must remain 0"),
        c("c_failure_infra_friction", "failure_infra_friction", "Infrastructure friction failures must remain 0"),
        c("c_failure_gate_aborted", "failure_gate_aborted", "Gate aborted failures must remain 0"),
    ];
    let spec = IntentSpec::new(t("delivery-conservation"), NonEmpty::new(vec![t("Wall-clock phases plus unaccounted_ms conserve to total_ms with zero wall_gap_ms"), t("Every delivery event classifies into a responsibility domain with zero unclassified events"), t("Every delivery intervention attributes to a known actor with zero ambiguous actors")]).expect("ne"), NonEmpty::new(vec![t("Silently drop wall-clock gaps, unclassified events, or ambiguous actor attributions"), t("Normalize infrastructure friction or gate aborts as expected delivery outcomes")]).expect("ne"), NonEmpty::new(ws).expect("ne"), Vec::new());
    IntentChain::new(NonEmpty::new(vec![spec]).expect("ne"), Vec::new())
}

/// Format a compact 1-line summary of [`IntentDrift`] items bounded to `max_bytes`.
#[rustfmt::skip]
pub fn format_intent_drift_summary(drifts: &[IntentDrift], max_bytes: usize) -> String {
    if drifts.is_empty() { return clip_utf8("intent_drift: clean", max_bytes); }
    let items: Vec<_> = drifts.iter().map(|d| format!("{}({}={}>{})", d.witness_id.as_str(), d.metric.as_str(), d.observed, d.max_violation)).collect();
    clip_utf8(&format!("intent_drift: {} violation(s) [{}]", drifts.len(), items.join(", ")), max_bytes)
}

/// Verify an [`IntentSpec`] against contract `acceptance` criteria (and optional `producer`).
#[rustfmt::skip]
pub fn contract_intent_violations(spec: &IntentSpec, acceptance: &[Acceptance], producer: Option<&str>) -> Vec<IntentViolation> {
    use {Acceptance as A, WitnessOracle as O};
    let mut ivs = verify_node(spec, true, producer);
    let list = if acceptance.is_empty() { &[A::Review {}][..] } else { acceptance };
    for wt in spec.witnesses.iter() {
        let miss = match wt.oracle() {
            Some(O::Check { name }) => !list.contains(&A::Check { name: name.clone() }),
            Some(O::Test { name }) => !list.contains(&A::Test { name: name.clone() }),
            Some(O::Scenario { name }) => !list.contains(&A::Scenario { name: name.clone() }),
            Some(O::Conservation { .. }) => list.iter().all(|a| matches!(a, A::Review {})),
            None => false,
        };
        emit!(miss => ivs, WitnessAcceptanceUnmatched { node_id: spec.id.clone(), witness_id: wt.id().clone(), oracle: wt.oracle().cloned().expect("oracle") });
    }
    ivs
}

pub(super) fn verify_link_intent(
    index: usize,
    ctr: &TaskContract,
    producer: &Text<200>,
    producer_model: Option<&Text<200>>,
    out: &mut CVs,
) {
    let Some(spec) = &ctr.intent else {
        return;
    };
    let label = producer_model.map_or(producer.as_str(), Text::as_str);
    for violation in contract_intent_violations(spec, &ctr.acceptance, Some(label)) {
        out.push(ChainViolation::IntentViolation { index, violation });
    }
}
