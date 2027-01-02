//! Shared `.intent` spec-net verification and adversarial mutation scaffolding
//! for `spawn-core` integration tests (`intent_spec_net_phase{2..6}`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use spawn_core::coord::{
    Acceptance, IntentChain, IntentSpec, IntentViolation, NonEmpty, Text, TightnessCheck,
    TightnessCheckKind, Witness, WitnessOracle, contract_intent_violations, parse_intent_document,
    parse_intent_dsl, verify_intent_chain,
};

pub struct SpecSource {
    pub label: &'static str,
    pub node: &'static str,
    pub source: &'static str,
}

pub struct RuleMap {
    pub rule: &'static str,
    pub positive: &'static [&'static str],
    pub counterexample: &'static [&'static str],
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn parse_chain(source: &str) -> IntentChain {
    parse_intent_dsl(source).expect("spec must parse as .intent DSL")
}

fn single_spec(chain: &IntentChain) -> IntentSpec {
    assert_eq!(chain.nodes.len(), 1);
    chain.nodes[0].clone()
}

fn chain_of(spec: IntentSpec) -> IntentChain {
    IntentChain {
        nodes: NonEmpty::new(vec![spec]).expect("non-empty nodes"),
        edges: Vec::new(),
    }
}

fn expect_violation(chain: &IntentChain, label: &str) -> Vec<IntentViolation> {
    verify_intent_chain(chain, true)
        .err()
        .unwrap_or_else(|| panic!("{label}: mutated spec must be rejected"))
}

fn collect_rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !matches!(name, ".git" | "target" | "node_modules") {
                collect_rust_sources(&path, out);
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn strip_block_comments(src: &str) -> String {
    let (b, mut out, mut i) = (src.as_bytes(), Vec::with_capacity(src.len()), 0usize);
    while i < b.len() {
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                out.push(b[i]);
                i += 1;
            }
            continue;
        }
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            let mut depth = 1usize;
            out.extend_from_slice(b"  ");
            i += 2;
            while i < b.len() && depth > 0 {
                if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
                    depth += 1;
                    out.extend_from_slice(b"  ");
                    i += 2;
                } else if b[i] == b'*' && i + 1 < b.len() && b[i + 1] == b'/' {
                    depth -= 1;
                    out.extend_from_slice(b"  ");
                    i += 2;
                } else {
                    out.push(if b[i] == b'\n' { b'\n' } else { b' ' });
                    i += 1;
                }
            }
            continue;
        }
        let boundary = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        let raw_prefix = if !boundary {
            None
        } else if b[i] == b'r' {
            Some(i + 1)
        } else if matches!(b[i], b'b' | b'c') && i + 1 < b.len() && b[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_prefix {
            let mut hashes = 0usize;
            while j < b.len() && b[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < b.len() && b[j] == b'"' {
                let start = i;
                j += 1;
                while j < b.len() {
                    if b[j] == b'"'
                        && j + hashes < b.len()
                        && b[j + 1..=j + hashes].iter().all(|&c| c == b'#')
                    {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                out.extend_from_slice(&b[start..j]);
                i = j;
                continue;
            }
        }
        if b[i] == b'"' {
            let start = i;
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' {
                    i += 2;
                } else if b[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            let end = i.min(b.len());
            out.extend_from_slice(&b[start..end]);
            i = end;
            continue;
        }
        if b[i] == b'\'' && i + 1 < b.len() {
            let close = if b[i + 1] == b'\\' {
                (i + 2..b.len().min(i + 12)).find(|&k| b[k] == b'\'')
            } else if i + 2 < b.len() && b[i + 2] == b'\'' {
                Some(i + 2)
            } else {
                None
            };
            if let Some(c) = close {
                out.extend_from_slice(&b[i..=c]);
                i = c + 1;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_default()
}

fn is_attribute_line(line: &str) -> bool {
    let b = line.as_bytes();
    if b.first() != Some(&b'#') {
        return false;
    }
    let mut j = 1;
    if b.get(j) == Some(&b'!') {
        j += 1;
    }
    while b.get(j).is_some_and(u8::is_ascii_whitespace) {
        j += 1;
    }
    b.get(j) == Some(&b'[')
}

fn attr_open_brackets(attr: &str) -> i32 {
    attr.bytes().fold(0, |d, b| {
        d + if b == b'[' {
            1
        } else if b == b']' {
            -1
        } else {
            0
        }
    })
}

fn scan_rust_test_fns(src: &str, fns: &mut BTreeSet<String>) {
    let lines: Vec<&str> = src.lines().collect();
    let (mut i, mut pending_test, mut disabled) = (0usize, false, false);
    while i < lines.len() {
        let line = lines[i].trim();
        i += 1;
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if is_attribute_line(line) {
            let mut attr = line.to_string();
            while attr_open_brackets(&attr) > 0 && i < lines.len() {
                attr.push(' ');
                attr.push_str(lines[i].trim());
                i += 1;
            }
            let normalized: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
            if normalized.contains("ignore")
                || normalized.contains("cfg(any())")
                || normalized.contains("cfg(not(")
            {
                disabled = true;
            }
            if !normalized.contains("cfg(")
                && (normalized.starts_with("#[test]") || normalized.contains("::test]"))
            {
                pending_test = true;
            }
            continue;
        }
        if pending_test
            && !disabled
            && let Some(after) = line.split("fn ").nth(1)
        {
            let name: String = after
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                .collect();
            if !name.is_empty() {
                fns.insert(name);
            }
        }
        pending_test = false;
        disabled = false;
    }
}

fn real_rust_test_names(root: &Path) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut sources, mut fns, mut targets) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
    collect_rust_sources(&root.join("crates"), &mut sources);
    for path in sources {
        let rel_s = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        let parts: Vec<&str> = rel_s.split('/').collect();
        if parts.len() == 4
            && parts[0] == "crates"
            && parts[2] == "tests"
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            targets.insert(stem.to_string());
        }
        let Ok(source) = fs::read_to_string(&path) else {
            continue;
        };
        scan_rust_test_fns(&strip_block_comments(&source), &mut fns);
    }
    (fns, targets)
}

fn real_check_names(root: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if let Ok(gate) = fs::read_to_string(root.join("gate.toml")) {
        for raw in gate.lines() {
            let line = raw.trim();
            for key in ["id = \"", "name = \""] {
                if let Some(rest) = line.strip_prefix(key)
                    && let Some(value) = rest.split('"').next()
                    && !value.is_empty()
                {
                    names.insert(value.to_string());
                }
            }
        }
    }
    for sub in ["scripts", "scripts/blackbox"] {
        let Ok(entries) = fs::read_dir(root.join(sub)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                names.insert(stem.to_string());
            }
        }
    }
    names
}

fn missing_oracle_anchors(
    spec: &IntentSpec,
    real_tests: &BTreeSet<String>,
    real_checks: &BTreeSet<String>,
) -> Vec<String> {
    spec.witnesses
        .iter()
        .filter_map(|witness| {
            let anchored = match witness.oracle() {
                Some(WitnessOracle::Test { name }) => real_tests.contains(name.as_str()),
                Some(WitnessOracle::Check { name }) => real_checks.contains(name.as_str()),
                Some(WitnessOracle::Scenario { .. } | WitnessOracle::Conservation { .. })
                | None => false,
            };
            if anchored {
                None
            } else {
                Some(witness.id().as_str().to_string())
            }
        })
        .collect()
}

fn assert_rule_map(label: &str, node: &IntentSpec, rules: &[RuleMap]) {
    let witnesses: BTreeMap<&str, &Witness> = node
        .witnesses
        .iter()
        .map(|w| (w.id().as_str(), w))
        .collect();
    let holds: BTreeSet<&str> = node.must_hold.iter().map(Text::as_str).collect();
    let must_nots: BTreeSet<&str> = node.must_not.iter().map(Text::as_str).collect();
    let hold_rules: BTreeSet<&str> = rules
        .iter()
        .filter(|r| !r.positive.is_empty())
        .map(|r| r.rule)
        .collect();
    let must_not_rules: BTreeSet<&str> = rules
        .iter()
        .filter(|r| !r.counterexample.is_empty())
        .map(|r| r.rule)
        .collect();
    assert_eq!(holds, hold_rules, "{label}: must_hold rule map drift");
    assert_eq!(
        must_nots, must_not_rules,
        "{label}: must_not rule map drift"
    );

    let mut mapped = BTreeSet::new();
    for rule in rules {
        for id in rule.positive {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{label}: missing positive witness '{id}'"));
            assert!(
                witness.is_positive(),
                "{label}: witness '{id}' must be positive for rule '{}'",
                rule.rule
            );
            mapped.insert(*id);
        }
        for id in rule.counterexample {
            let witness = witnesses
                .get(id)
                .unwrap_or_else(|| panic!("{label}: missing counterexample witness '{id}'"));
            assert!(
                !witness.is_positive(),
                "{label}: witness '{id}' must be a counterexample for rule '{}'",
                rule.rule
            );
            mapped.insert(*id);
        }
    }
    assert_eq!(
        mapped,
        witnesses.keys().copied().collect::<BTreeSet<_>>(),
        "{label}: every witness must anchor at least one rule"
    );
}

fn filter_witnesses(spec: &IntentSpec, keep: impl Fn(&Witness) -> bool) -> IntentChain {
    let ws: Vec<Witness> = spec.witnesses.iter().filter(|w| keep(w)).cloned().collect();
    chain_of(IntentSpec {
        witnesses: NonEmpty::new(ws).expect("filtered witnesses"),
        ..spec.clone()
    })
}

fn assert_witness_mutations(
    label: &str,
    spec: &IntentSpec,
    real_tests: &BTreeSet<String>,
    real_checks: &BTreeSet<String>,
) {
    for idx in 0..spec.witnesses.len() {
        let witness_id = spec.witnesses[idx].id().as_str().to_string();
        let mut unanchored = spec.clone();
        let mut ws = unanchored.witnesses.clone().into_inner();
        match &mut ws[idx] {
            Witness::Positive { oracle, .. } | Witness::Counterexample { oracle, .. } => {
                *oracle = None;
            }
        }
        unanchored.witnesses = NonEmpty::new(ws).expect("witnesses");
        let errs = expect_violation(
            &chain_of(unanchored),
            &format!("{label}: unanchored {witness_id}"),
        );
        assert!(
            errs.iter().any(|v| matches!(
                v,
                IntentViolation::UnanchoredWitness { witness_id: id, .. }
                    if id.as_str() == witness_id
            )),
            "{label}: unanchored '{witness_id}' produced {errs:?}"
        );

        let mut duplicated = spec.clone();
        let mut ws = duplicated.witnesses.clone().into_inner();
        ws.push(ws[idx].clone());
        duplicated.witnesses = NonEmpty::new(ws).expect("witnesses");
        let errs = expect_violation(
            &chain_of(duplicated),
            &format!("{label}: duplicate {witness_id}"),
        );
        assert!(
            errs.iter().any(|v| matches!(
                v,
                IntentViolation::DuplicateWitnessId { witness_id: id, .. }
                    if id.as_str() == witness_id
            )),
            "{label}: duplicate '{witness_id}' produced {errs:?}"
        );

        let mut tampered = spec.clone();
        let mut ws = tampered.witnesses.clone().into_inner();
        match &mut ws[idx] {
            Witness::Positive { oracle, .. } | Witness::Counterexample { oracle, .. } => {
                *oracle = Some(WitnessOracle::Test {
                    name: Text::new("tampered_nonexistent_oracle_test").expect("name"),
                });
            }
        }
        tampered.witnesses = NonEmpty::new(ws).expect("witnesses");
        assert!(
            verify_intent_chain(&chain_of(tampered.clone()), true).is_ok(),
            "{label}: tampered oracle stays structurally valid"
        );
        let missing = missing_oracle_anchors(&tampered, real_tests, real_checks);
        assert!(
            missing.contains(&witness_id),
            "{label}: tampered witness '{witness_id}' must fail real-test anchoring, got {missing:?}"
        );
    }
}

fn assert_boundary_mutations(label: &str, spec: &IntentSpec) {
    let errs = expect_violation(
        &filter_witnesses(spec, Witness::is_positive),
        &format!("{label}: no counterexample"),
    );
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::MissingCounterexampleWitness { .. })),
        "{label}: missing counterexample produced {errs:?}"
    );
    let errs = expect_violation(
        &filter_witnesses(spec, |w| !w.is_positive()),
        &format!("{label}: no positive"),
    );
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::MissingPositiveWitness { .. })),
        "{label}: missing positive produced {errs:?}"
    );
    let mut overlap = spec.clone();
    let mut mn = overlap.must_not.clone().into_inner();
    let first_hold = overlap.must_hold[0].as_str().to_string();
    mn.push(Text::new(format!("{first_hold}!")).expect("overlap"));
    overlap.must_not = NonEmpty::new(mn).expect("must_not");
    let errs = expect_violation(&chain_of(overlap), &format!("{label}: overlap"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::BoundaryOverlap { .. })),
        "{label}: overlap produced {errs:?}"
    );
}

fn assert_tightness_mutations(label: &str, spec: &IntentSpec) {
    let known_ce = spec
        .witnesses
        .iter()
        .find(|w| !w.is_positive())
        .expect("counterexample")
        .id()
        .clone();
    let mut tight = spec.clone();
    tight.tightness_checks.push(TightnessCheck {
        kind: TightnessCheckKind::AdversarialSpecGaming {},
        author_id: Text::new("claude-3").expect("author"),
        reviewer_id: Text::new("gpt-4").expect("reviewer"),
        surviving_exploits: vec![known_ce],
    });
    verify_intent_chain(&chain_of(tight.clone()), true)
        .unwrap_or_else(|e| panic!("{label}: valid tightness failed: {e:?}"));

    let acceptance: Vec<Acceptance> = spec
        .witnesses
        .iter()
        .filter_map(|w| match w.oracle() {
            Some(WitnessOracle::Test { name }) => Some(Acceptance::Test { name: name.clone() }),
            _ => None,
        })
        .collect();
    let cross = contract_intent_violations(&tight, &acceptance, Some("claude-sonnet-4-5"));
    assert!(
        !cross
            .iter()
            .any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })),
        "{label}: cross-family tightness must pass: {cross:?}"
    );
    let producer = contract_intent_violations(&tight, &acceptance, Some("openai/gpt-4o"));
    assert!(
        producer.iter().any(|v| matches!(
            v,
            IntentViolation::SelfReviewedTightness { actor_id, .. }
                if actor_id.as_str() == "gpt-4"
        )),
        "{label}: producer-family reviewer must fail: {producer:?}"
    );

    let mut self_review = tight.clone();
    self_review.tightness_checks[0].reviewer_id = Text::new("anthropic/claude-opus-4").expect("rv");
    let errs = expect_violation(&chain_of(self_review), &format!("{label}: self review"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::SelfReviewedTightness { .. })),
        "{label}: self review produced {errs:?}"
    );
    let mut unclosed = tight;
    unclosed.tightness_checks[0].surviving_exploits =
        vec![Text::new("c_unknown_exploit").expect("exploit")];
    let errs = expect_violation(&chain_of(unclosed), &format!("{label}: unclosed exploit"));
    assert!(
        errs.iter()
            .any(|v| matches!(v, IntentViolation::UnclosedExploit { .. })),
        "{label}: unclosed exploit produced {errs:?}"
    );

    let missing_reviewer = "node t\n  must_hold: holds\n  must_not: fails\n  positive p1 oracle=check:fmt: ok\n  counterexample c1 oracle=check:fmt: bad\n  tightness adversarial_spec_gaming author=deepseek-v3\n";
    let err = parse_intent_dsl(missing_reviewer)
        .expect_err("tightness missing a reviewer field must be rejected at parse");
    assert!(err.contains("tightness"), "{label}: {err}");
}

pub fn verify_phase_specs(
    specs: &[SpecSource],
    rule_maps: fn(&str) -> &'static [RuleMap],
    require_test_fn_only: bool,
) {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    let mut real_tests = real_fns.clone();
    real_tests.extend(real_targets);
    for spec in specs {
        let chain = parse_chain(spec.source);
        let receipt = verify_intent_chain(&chain, true)
            .unwrap_or_else(|violations| panic!("{}: verify: {violations:?}", spec.label));
        assert_eq!((receipt.node_count, receipt.edge_count), (1, 0));
        let node = single_spec(&chain);
        assert_eq!(node.id.as_str(), spec.node);
        let json = serde_json::to_vec(&chain).expect("intent chain json");
        assert_eq!(
            parse_intent_document(&json).expect("json decode"),
            chain,
            "{}: JSON round-trip must preserve the chain",
            spec.label
        );
        if require_test_fn_only {
            let missing = missing_oracle_anchors(&node, &real_fns, &real_checks);
            assert!(
                missing.is_empty(),
                "{}: every witness must anchor a real #[test] fn, missing {missing:?}",
                spec.label
            );
            for witness in node.witnesses.iter() {
                assert!(
                    matches!(witness.oracle(), Some(WitnessOracle::Test { .. })),
                    "{}: witness '{}' must use a real test oracle",
                    spec.label,
                    witness.id().as_str()
                );
                if let Some(WitnessOracle::Test { name }) = witness.oracle() {
                    assert!(
                        real_fns.contains(name.as_str()),
                        "{}: oracle '{}' must resolve to a real #[test] fn in the workspace",
                        spec.label,
                        name.as_str()
                    );
                }
            }
        } else {
            let missing = missing_oracle_anchors(&node, &real_tests, &real_checks);
            assert!(
                missing.is_empty(),
                "{}: every witness must anchor a real test or check, missing {missing:?}",
                spec.label
            );
        }
        assert_rule_map(spec.label, &node, rule_maps(spec.label));
    }
}

pub fn assert_phase_mutations(specs: &[SpecSource]) {
    let root = repo_root();
    let (real_fns, real_targets) = real_rust_test_names(&root);
    let real_checks = real_check_names(&root);
    let mut real_tests = real_fns;
    real_tests.extend(real_targets);
    for source in specs {
        let chain = parse_chain(source.source);
        let spec = single_spec(&chain);
        assert_witness_mutations(source.label, &spec, &real_tests, &real_checks);
        assert_boundary_mutations(source.label, &spec);
        assert_tightness_mutations(source.label, &spec);
    }
}
