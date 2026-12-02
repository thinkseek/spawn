//! Offline golden replay evaluator exercising `spawn_core::observe` and `spawn_jev`.
//!
//! The Tier-2 resolution (perpetual folding, narrowing, wait-reason
//! derivation, attention and trailing-`HUMAN:` override) is not duplicated
//! here: every captured reply is resolved by
//! [`spawn_core::observe::resolve_model_verdict`], the same pure helper the
//! live [`spawn_core::observe::Observer`] uses.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use serde::Deserialize;
use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use spawn_core::observation::{Ambiguity, SemanticState, WaitReason};
use spawn_core::observe::{
    JudgeInput, RulesVerdict, resolve_certain_verdict, resolve_model_verdict, rules,
};
use spawn_jev::{build_request, parse_reply};

use crate::dataset::{CaseTier, EvalError, GoldenCase, GoldenDataset};
use crate::metrics::{
    BinaryMetrics, CaseOutcome, CaseStatus, ConfusionMatrix, ContractSummary, EvalReport,
};

/// Resolved Tier-2 evaluation for one golden case.
struct Tier2Eval {
    state: SemanticState,
    wait_reason: Option<WaitReason>,
    needs_you: bool,
    attention_reason: Option<String>,
    contract_ok: bool,
    errors: Vec<String>,
}

/// Evaluate all cases stored in the JSON file at `path`.
pub fn evaluate_dataset_path(path: &Path) -> Result<EvalReport, EvalError> {
    let dataset = GoldenDataset::load(path)?;
    Ok(evaluate_dataset(&dataset))
}

/// Evaluate every scenario in `dataset` and aggregate metrics.
pub fn evaluate_dataset(dataset: &GoldenDataset) -> EvalReport {
    let mut confusion = ConfusionMatrix::default();
    let mut needs_you = BinaryMetrics::default();
    let mut contract = ContractSummary::default();
    let mut outcomes = Vec::with_capacity(dataset.cases.len());
    let mut passed_cases = 0;
    let mut structural_failures = 0;

    for case in &dataset.cases {
        let outcome = evaluate_case(case);
        confusion.record(outcome.expected_state, outcome.predicted_state);
        needs_you.record(outcome.expected_needs_you, outcome.predicted_needs_you);
        structural_failures += outcome.structural_failures;
        if case.tier == CaseTier::Jev {
            contract.total += 1;
            if outcome.contract_ok {
                contract.passed += 1;
            } else {
                // R4 P2-5: only wire-contract / Tier-2 shape messages consume
                // the contract-failure budget. Expectation mismatches live in
                // `outcome.errors` but are deliberately excluded here so a
                // state/wait-reason drift cannot crowd out real `stuck.noul`
                // contract failures.
                for err in &outcome.contract_errors {
                    contract.failures.push(format!("{}: {err}", case.id));
                }
            }
        }
        if outcome.is_passed() {
            passed_cases += 1;
        }
        outcomes.push(outcome);
    }

    EvalReport {
        total_cases: dataset.cases.len(),
        passed_cases,
        accuracy: confusion.accuracy(),
        confusion,
        needs_you,
        contract,
        structural_failures,
        outcomes,
    }
}

/// Evaluate a single curated snapshot case against `rules()`, `spawn_jev`,
/// and the shared [`resolve_model_verdict`] resolution.
pub fn evaluate_case(case: &GoldenCase) -> CaseOutcome {
    // `errors` carries every diagnostic (contract + expectation) for the
    // rendered report and `status`. `contract_errors` is the budgeted subset
    // that feeds `ContractSummary::failures`; expectation mismatches are
    // appended to `errors` only by `check_expectations` below.
    let mut errors = Vec::new();
    let mut contract_errors = Vec::new();
    let mut structural_failures = 0usize;
    let verdict = rules(&case.input);

    let (
        predicted_state,
        observed_ambiguity,
        observed_wait_reason,
        predicted_needs_you,
        observed_attention_reason,
        contract_ok,
    ) = match (case.tier, verdict) {
        (CaseTier::Rules, RulesVerdict::Certain { state }) => {
            // The deterministic Tier-1 outcome is resolved by the same shared
            // helper the live `Observer::certain` uses, so a production
            // change to wait-reason or attention derivation is exercised by
            // golden replay instead of a copy that can drift green.
            let certain = resolve_certain_verdict(state, &case.input);
            (
                certain.state,
                None,
                certain.wait_reason,
                certain.attention,
                certain.attention_reason,
                true,
            )
        }
        (CaseTier::Rules, RulesVerdict::Ambiguous { ambiguity, guess }) => {
            // A Rules-tier fixture whose rules verdict is Ambiguous is a
            // structural tier-shape mismatch. It is recorded on `errors` and
            // counted as a structural failure; it is not a Jev wire-contract
            // failure (this arm never enters `ContractSummary`).
            errors.push(format!(
                "expected RulesVerdict::Certain, got Ambiguous({ambiguity:?}, guess={guess:?})"
            ));
            structural_failures += 1;
            (guess, Some(ambiguity), None, true, None, true)
        }
        (CaseTier::Jev, RulesVerdict::Certain { state }) => {
            // R4 P2-5: this Tier-2 verdict-shape mismatch is a structural
            // contract error and therefore belongs to `contract_errors` (it
            // consumes the contract-failure budget), while the predicted
            // deterministic fields are populated cleanly from the shared
            // Tier-1 helper so expectation checks compare the real production
            // semantics rather than a hardcoded approximation.
            contract_errors.push(format!(
                "expected RulesVerdict::Ambiguous for Tier-2 replay, got Certain({state:?})"
            ));
            structural_failures += 1;
            let certain = resolve_certain_verdict(state, &case.input);
            (
                certain.state,
                None,
                certain.wait_reason,
                certain.attention,
                certain.attention_reason,
                false,
            )
        }
        (CaseTier::Jev, RulesVerdict::Ambiguous { ambiguity, guess }) => {
            let tier2 = evaluate_tier2(case, ambiguity, guess);
            // Every Tier-2 diagnostic (request/reply wire validation, missing
            // reply, parse failure) is a wire-contract / shape error.
            contract_errors.extend(tier2.errors);
            (
                tier2.state,
                Some(ambiguity),
                tier2.wait_reason,
                tier2.needs_you,
                tier2.attention_reason,
                tier2.contract_ok,
            )
        }
    };

    // Preserve all contract diagnostics on the full `errors` list BEFORE the
    // expectation checks run, so expectation mismatches append only to
    // `errors` and never to `contract_errors`.
    errors.extend(contract_errors.iter().cloned());

    structural_failures += check_expectations(
        case,
        predicted_state,
        observed_ambiguity,
        observed_wait_reason,
        predicted_needs_you,
        observed_attention_reason.as_deref(),
        &mut errors,
    );

    let status = if errors.is_empty() {
        CaseStatus::Passed
    } else {
        CaseStatus::Failed
    };
    CaseOutcome {
        id: case.id.clone(),
        expected_state: case.expected.state,
        predicted_state,
        expected_ambiguity: case.expected.ambiguity,
        observed_ambiguity,
        observed_wait_reason,
        expected_needs_you: case.expected.needs_you,
        predicted_needs_you,
        observed_attention_reason,
        contract_ok,
        errors,
        contract_errors,
        structural_failures,
        status,
    }
}

/// Replay one Tier-2 case: build and validate the wire request, strictly
/// validate the captured reply completeness, parse it with the lenient
/// `spawn_jev::parse_reply`, and resolve the verdict through the shared
/// production helper.
fn evaluate_tier2(case: &GoldenCase, ambiguity: Ambiguity, guess: SemanticState) -> Tier2Eval {
    let mut errors = Vec::new();
    let mut request_input = case.input.clone();
    request_input.ambiguity = Some(ambiguity);

    let request_json = build_request(&request_input);
    let mut contract_ok = validate_jev_request(&request_json, &request_input, &mut errors);

    let Some(reply_body) = case.jev_reply.as_deref() else {
        errors.push("missing jev_reply for Tier-2 case".to_string());
        return Tier2Eval {
            state: guess,
            wait_reason: Some(WaitReason::JudgeUnavailable),
            needs_you: true,
            attention_reason: Some("judge_unavailable".to_string()),
            contract_ok: false,
            errors,
        };
    };

    // Fixture completeness is stricter than the live parser: a captured
    // golden reply must carry every answer with valid types and values, or an
    // incomplete fixture could silently replay as a clamped guess.
    if !validate_golden_jev_reply(reply_body, &mut errors) {
        contract_ok = false;
    }

    let raw = match parse_reply(reply_body) {
        Ok(judgement) => judgement,
        Err(error) => {
            errors.push(format!("spawn_jev::parse_reply failed: {error}"));
            contract_ok = false;
            return Tier2Eval {
                state: guess,
                wait_reason: Some(WaitReason::JudgeUnavailable),
                needs_you: true,
                attention_reason: Some("judge_unavailable".to_string()),
                contract_ok,
                errors,
            };
        }
    };

    // The shared helper reads the trailing HUMAN: signal from `reply`; the
    // dataset keeps that text in a separate `human_reply` field because
    // `JudgeInput.reply` is `#[serde(skip)]` and the wire request was already
    // built and validated from the pristine input above.
    request_input.reply.clone_from(&case.human_reply);
    let verdict = resolve_model_verdict(&request_input, ambiguity, guess, &raw);

    Tier2Eval {
        state: verdict.state,
        wait_reason: verdict.wait_reason,
        needs_you: verdict.attention,
        attention_reason: verdict.attention_reason,
        contract_ok,
        errors,
    }
}

/// Strictly validate a captured Tier-2 Jev reply body against the canonical
/// three-answer wire shape.
///
/// `spawn_jev::parse_reply` stays lenient (it extracts whatever it can and
/// clamps bad confidence) because that is right for a live judge; golden
/// fixtures, by contrast, must be complete: the `semantic_state` answer must
/// name a known state via `choice` or carry a usable `probabilities` map plus
/// a finite `[0, 1]` confidence, and both yes/no answers (`needs_human`,
/// `stuck`) must carry a finite `[0, 1]` `noul` probability. Every present
/// probability entry must use a known state key and a finite `[0, 1]` value.
fn validate_golden_jev_reply(body: &str, errors: &mut Vec<String>) -> bool {
    // R5 P2-6: reject duplicate object keys in the RAW body before any
    // `serde_json::Value` parse collapses them (last value wins). The
    // streaming walker below decodes `\uXXXX` escapes, so a literal key and
    // its Unicode-escaped spelling collide.
    if let Err(duplicate_error) = reject_duplicate_json_keys(body) {
        errors.push(format!("golden jev_reply {duplicate_error}"));
        return false;
    }

    let parsed: Value = match serde_json::from_str(body) {
        Ok(value) => value,
        Err(err) => {
            errors.push(format!("golden jev_reply is not valid JSON: {err}"));
            return false;
        }
    };
    let Some(answers) = parsed.get("answers").and_then(Value::as_object) else {
        errors.push("golden jev_reply must contain an object 'answers'".to_string());
        return false;
    };
    let Some(state_answer) = answers.get("semantic_state").and_then(Value::as_object) else {
        errors.push("answers.semantic_state must be an object".to_string());
        return false;
    };

    let mut ok = validate_state_answer(state_answer, errors);
    for question in ["needs_human", "stuck"] {
        if !validate_noul_answer(answers, question, errors) {
            ok = false;
        }
    }
    ok
}

/// Validate that `body` parses as JSON with no duplicate object keys at any
/// nesting depth, returning the raw `serde_json::Error`.
///
/// This is the shared streaming-walker entry point used by the outer golden
/// dataset loader (`crate::dataset::GoldenDataset::from_json_str`) as well as
/// the captured Jev reply/request validators below. Unlike
/// `serde_json::from_str::<Value>`, the [`JsonDuplicateProbe`] visitor never
/// buffers an object into a `Map`, so duplicate keys cannot be silently
/// collapsed to the last value. Keys are decoded by the deserializer before
/// comparison, so a literal key and the same key written with Unicode
/// `\uXXXX` escapes collide in the seen set. The error names the dotted path
/// to the duplicated key (array elements use a `[n]` suffix).
pub(crate) fn check_no_duplicate_json_keys(body: &str) -> Result<(), serde_json::Error> {
    serde_json::from_str::<JsonDuplicateProbe>(body).map(|_| ())
}

/// Walk a raw JSON body with [`check_no_duplicate_json_keys`] and render the
/// duplicate-key/parse error as a human-readable string for validation
/// reports.
fn reject_duplicate_json_keys(body: &str) -> Result<(), String> {
    check_no_duplicate_json_keys(body).map_err(|error| error.to_string())
}

/// R6 P2-4: scan an entire raw Jev *request* for duplicate object keys at
/// every level.
///
/// `validate_jev_request` previously parsed the request with
/// `serde_json::from_str::<Value>`, which collapses repeated keys (last value
/// wins): a request carrying two `model`, two `state`, or two
/// `questions.needs_human` objects could therefore pass validation with the
/// conflicting first copy silently discarded. This reuses the streaming
/// walker from [`reject_duplicate_json_keys`] (which decodes `\uXXXX` escapes
/// before comparing keys) and runs BEFORE the collapsing `Value` parse. The
/// criteria-specific ordered-key probe (`parse_criteria_keys_strict`) remains
/// in place for the exact wire-order contract.
fn validate_no_duplicate_json_keys(request_json: &str) -> Result<(), String> {
    reject_duplicate_json_keys(request_json)
}

/// Root deserialization shape for the duplicate-key walk: the visitor itself
/// consumes the whole document and returns the unit marker.
struct JsonDuplicateProbe;

impl<'de> Deserialize<'de> for JsonDuplicateProbe {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(JsonKeyVisitor {
            path: String::new(),
        })?;
        Ok(JsonDuplicateProbe)
    }
}

/// Join a parent dotted path with an object key. An empty parent yields just
/// the key (the document root).
fn join_json_path(parent: &str, key: &str) -> String {
    if parent.is_empty() {
        key.to_string()
    } else {
        format!("{parent}.{key}")
    }
}

/// A [`DeserializeSeed`] carrying the dotted path of the value it is about to
/// walk. The path is threaded through nested `next_value_seed` /
/// `next_element_seed` calls so a duplicate deep inside a reply is reported
/// with its full location.
struct JsonKeyPathSeed {
    /// Dotted path to this value; empty for the document root.
    path: String,
}

impl<'de> DeserializeSeed<'de> for JsonKeyPathSeed {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(JsonKeyVisitor { path: self.path })
    }
}

/// Visitor that checks every object's keys for repeats and recursively walks
/// nested objects and arrays. Leaf scalars are consumed and ignored.
struct JsonKeyVisitor {
    /// Dotted path to the object or array this visitor is walking.
    path: String,
}

impl<'de> Visitor<'de> for JsonKeyVisitor {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value with unique object keys at every level")
    }

    fn visit_map<M>(self, mut map: M) -> Result<(), M::Error>
    where
        M: MapAccess<'de>,
    {
        let mut seen = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            let key_path = join_json_path(&self.path, &key);
            if !seen.insert(key.clone()) {
                return Err(serde::de::Error::custom(format!(
                    "duplicate JSON key at path '{key_path}' (key '{key}')"
                )));
            }
            // Recurse into the value with the child path; the value is never
            // buffered into a `Value`/`Map`.
            map.next_value_seed(JsonKeyPathSeed { path: key_path })?;
        }
        Ok(())
    }

    fn visit_seq<M>(self, mut seq: M) -> Result<(), M::Error>
    where
        M: SeqAccess<'de>,
    {
        let mut index = 0;
        while let Some(()) = seq.next_element_seed(JsonKeyPathSeed {
            path: format!("{}[{index}]", self.path),
        })? {
            index += 1;
        }
        Ok(())
    }

    fn visit_bool<E>(self, _value: bool) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_i64<E>(self, _value: i64) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_u64<E>(self, _value: u64) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_f64<E>(self, _value: f64) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_str<E>(self, _value: &str) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_bytes<E>(self, _value: &[u8]) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        Ok(())
    }
}

/// Validate the `answers.semantic_state` object: a known `choice` (or a
/// usable probabilities distribution), a finite `[0, 1]` confidence, and
/// well-formed probability entries with known keys and in-range weights.
fn validate_state_answer(state_answer: &Map<String, Value>, errors: &mut Vec<String>) -> bool {
    let mut ok = true;

    match state_answer.get("choice").and_then(Value::as_str) {
        Some(key) if SemanticState::from_key(key).is_some() => {}
        Some(key) => {
            errors.push(format!(
                "answers.semantic_state.choice '{key}' is not a known SCREAMING_SNAKE state key"
            ));
            ok = false;
        }
        None => {
            // A probabilities-only answer (the captured unknown-terminal
            // shape) must carry POSITIVE finite mass over known state keys.
            // A map of all-zero weights (or one with no usable finite weight)
            // cannot resolve a state and is rejected instead of being
            // silently clamped to a guess.
            let positive_mass = state_answer
                .get("probabilities")
                .and_then(Value::as_object)
                .map_or(0.0, |map| {
                    map.iter()
                        .filter(|(key, _)| SemanticState::from_key(key).is_some())
                        .filter_map(|(_, value)| value.as_f64())
                        .filter(|weight| weight.is_finite())
                        .sum::<f64>()
                });
            if positive_mass <= 0.0 {
                errors.push(
                    "answers.semantic_state probabilities-only reply must carry positive \
                     finite probability mass (sum of known-state weights > 0); an all-zero \
                     probabilities map is rejected"
                        .to_string(),
                );
                ok = false;
            }
        }
    }

    match state_answer.get("confidence") {
        Some(Value::Number(number)) => match number.as_f64() {
            Some(confidence) if confidence.is_finite() && (0.0..=1.0).contains(&confidence) => {}
            _ => {
                errors.push(format!(
                    "answers.semantic_state.confidence must be a finite number in [0, 1], got {number}"
                ));
                ok = false;
            }
        },
        Some(other) => {
            errors.push(format!(
                "answers.semantic_state.confidence must be a number, got {other}"
            ));
            ok = false;
        }
        None => {
            errors.push("answers.semantic_state.confidence is required".to_string());
            ok = false;
        }
    }

    if let Some(probabilities) = state_answer.get("probabilities") {
        let Some(map) = probabilities.as_object() else {
            errors.push("answers.semantic_state.probabilities must be an object".to_string());
            return false;
        };
        for (key, value) in map {
            let key_ok = SemanticState::from_key(key).is_some();
            let value_ok = value
                .as_f64()
                .is_some_and(|weight| weight.is_finite() && (0.0..=1.0).contains(&weight));
            if !key_ok || !value_ok {
                errors.push(format!(
                    "answers.semantic_state.probabilities entry {key:?}={value} has an \
                     unknown state key or a non-finite/out-of-range weight"
                ));
                ok = false;
            }
        }
    }

    ok
}

/// Validate one yes/no answer (`needs_human` or `stuck`): an object carrying a
/// `noul` field that is a finite number in `[0, 1]`, the probability of a yes.
fn validate_noul_answer(
    answers: &Map<String, Value>,
    question: &str,
    errors: &mut Vec<String>,
) -> bool {
    let Some(answer) = answers.get(question).and_then(Value::as_object) else {
        errors.push(format!(
            "answers.{question} must be an object carrying a 'noul' yes-probability"
        ));
        return false;
    };
    match answer.get("noul") {
        Some(Value::Number(number)) => match number.as_f64() {
            Some(probability) if probability.is_finite() && (0.0..=1.0).contains(&probability) => {
                true
            }
            _ => {
                errors.push(format!(
                    "answers.{question}.noul must be a finite number in [0, 1], got {number}"
                ));
                false
            }
        },
        Some(other) => {
            errors.push(format!(
                "answers.{question}.noul must be a number in [0, 1], got {other}"
            ));
            false
        }
        None => {
            errors.push(format!(
                "answers.{question}.noul is required (the yes/no probability)"
            ));
            false
        }
    }
}

/// Strictly parse the nested `questions.semantic_state.criteria` object from
/// a raw request JSON string.
///
/// `serde_json::Value` silently collapses duplicate object keys (the last
/// value wins), so a duplicate `criteria` key would be invisible to the
/// value-based checks. This probe deserializes the raw token stream with a
/// dedicated [`serde::de::MapAccess`] visitor: it tracks every seen key in a
/// [`BTreeSet`] and errors immediately when a key repeats, while returning
/// the keys in wire order so the caller can still assert the exact
/// [`SemanticState::ALL`] ordering.
fn parse_criteria_keys_strict(request_json: &str) -> Result<Vec<String>, String> {
    /// Minimal deserialization shape leading to the criteria map. Unknown
    /// fields (`model`, `state`, the other questions, ...) are ignored.
    #[derive(Deserialize)]
    struct CriteriaProbe {
        questions: CriteriaQuestions,
    }

    /// The `questions` object; only `semantic_state` is inspected.
    #[derive(Deserialize)]
    struct CriteriaQuestions {
        semantic_state: CriteriaState,
    }

    /// The `questions.semantic_state` object; only `criteria` is inspected.
    #[derive(Deserialize)]
    struct CriteriaState {
        criteria: CriteriaKeys,
    }

    /// The ordered criteria keys, rejecting any duplicate key while streaming.
    struct CriteriaKeys(Vec<String>);

    impl<'de> Deserialize<'de> for CriteriaKeys {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct CriteriaKeysVisitor;

            impl<'de> serde::de::Visitor<'de> for CriteriaKeysVisitor {
                type Value = CriteriaKeys;

                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("a JSON object of semantic-state criteria")
                }

                fn visit_map<M>(self, mut map: M) -> Result<CriteriaKeys, M::Error>
                where
                    M: serde::de::MapAccess<'de>,
                {
                    let mut keys = Vec::new();
                    let mut seen = BTreeSet::new();
                    while let Some(key) = map.next_key::<String>()? {
                        if !seen.insert(key.clone()) {
                            return Err(serde::de::Error::custom(format!(
                                "questions.semantic_state.criteria contains duplicate key {key:?}"
                            )));
                        }
                        keys.push(key);
                        // Criteria values are descriptions; skip them without
                        // allocating a `Value`.
                        map.next_value::<serde::de::IgnoredAny>()?;
                    }
                    Ok(CriteriaKeys(keys))
                }
            }

            deserializer.deserialize_map(CriteriaKeysVisitor)
        }
    }

    serde_json::from_str::<CriteriaProbe>(request_json)
        .map(|probe| probe.questions.semantic_state.criteria.0)
        .map_err(|error| error.to_string())
}

/// Validate the request body produced by `spawn_jev::build_request`.
///
/// Checks, all against the parsed JSON (never a substring scan):
/// - the raw document has no duplicate object keys at any level (R6 P2-4,
///   via the streaming walker, before the collapsing `Value` parse);
/// - `model` is a non-empty trimmed string; the evaluator does not pin the
///   model name (model selection stays in `spawn-jev`);
/// - the entire embedded `state` object equals the exact serialized
///   [`JudgeInput`] the request was built from (phase wire fields,
///   ambiguity, task, screen tail, perpetual, exit status, ...);
/// - the three question `type` markers are the wire contract;
/// - the three question `instructions` fields are non-empty trimmed strings
///   (R8 P2-4): a missing, null, or whitespace-only prompt would render an
///   empty question to the model and is a request contract defect;
/// - the exact path `questions.semantic_state.criteria` is an object whose
///   raw streaming keys contain no duplicates and whose ordered keys are
///   exactly [`SemanticState::ALL`] in wire order, and every criteria value
///   is a non-empty trimmed string (R8 P2-4) so no option renders a blank
///   label;
/// - no provider/model allowlist or Seed constant is introduced here (PR
///   #404 compliance): the validator checks shape only and never names a
///   provider or pins a model.
fn validate_jev_request(
    request_json: &str,
    expected_input: &JudgeInput,
    errors: &mut Vec<String>,
) -> bool {
    let mut ok = true;
    // R6 P2-4: reject duplicate keys ANYWHERE in the raw request before the
    // `Value` parse collapses them (last value wins). This covers repeated
    // top-level `model`/`state` and nested `questions.needs_human`/... keys
    // outside the criteria object (the criteria path has its own strict
    // streaming probe below). The diagnostic phrasing keeps the literal
    // "duplicate key" substring used by the request contract tests.
    if let Err(duplicate_error) = validate_no_duplicate_json_keys(request_json) {
        errors.push(format!(
            "build_request request rejected: duplicate key in raw JSON ({duplicate_error})"
        ));
        return false;
    }
    let parsed: Value = match serde_json::from_str(request_json) {
        Ok(val) => val,
        Err(err) => {
            errors.push(format!("build_request emitted invalid JSON: {err}"));
            return false;
        }
    };

    match parsed.get("model").and_then(Value::as_str) {
        Some(model) if !model.trim().is_empty() => {}
        _ => {
            errors.push(
                "build_request request 'model' must be a non-empty trimmed string".to_string(),
            );
            ok = false;
        }
    }

    let Some(state_val) = parsed.get("state") else {
        errors.push("build_request missing 'state' field".to_string());
        return false;
    };
    let expected_state =
        serde_json::to_value(expected_input).expect("JudgeInput always serializes to JSON");
    if state_val != &expected_state {
        errors.push(format!(
            "wire state mismatch against build_request(&input): expected {expected_state}, \
             got {state_val}"
        ));
        ok = false;
    }

    if parsed
        .pointer("/questions/semantic_state/type")
        .and_then(Value::as_str)
        != Some("choice")
    {
        errors.push("questions.semantic_state.type must be 'choice'".to_string());
        ok = false;
    }
    if parsed
        .pointer("/questions/needs_human/type")
        .and_then(Value::as_str)
        != Some("noul")
    {
        errors.push("questions.needs_human.type must be 'noul'".to_string());
        ok = false;
    }
    if parsed
        .pointer("/questions/stuck/type")
        .and_then(Value::as_str)
        != Some("noul")
    {
        errors.push("questions.stuck.type must be 'noul'".to_string());
        ok = false;
    }

    // R8 P2-4: every question prompt must be a non-empty trimmed string.
    if !validate_question_instructions(&parsed, errors) {
        ok = false;
    }

    // Navigate to the exact criteria object and validate its entry types
    // through the parsed `Value`. Note that without serde_json's
    // `preserve_order` feature `serde_json::Map` is a BTreeMap and iterates
    // keys alphabetically, so this `criteria_map` loop must NOT be used for
    // the wire-order contract; order is enforced against the raw text by the
    // streaming visitor below.
    let Some(criteria) = parsed.pointer("/questions/semantic_state/criteria") else {
        errors.push("questions.semantic_state.criteria is missing".to_string());
        ok = false;
        return ok;
    };
    let Some(criteria_map) = criteria.as_object() else {
        errors.push("questions.semantic_state.criteria must be a JSON object".to_string());
        ok = false;
        return ok;
    };
    // The ordered-key contract is enforced against the RAW wire text by the
    // streaming visitor above: it rejects duplicate keys (which `Value`
    // collapses to the last entry) and returns the exact wire order to compare
    // with [`SemanticState::ALL`]. The `criteria_map` value check below still
    // validates every entry's type through the parsed `Value`.
    match parse_criteria_keys_strict(request_json) {
        Ok(actual_keys) => {
            let expected_keys: Vec<&str> =
                SemanticState::ALL.iter().map(|state| state.key()).collect();
            let actual_keys: Vec<&str> = actual_keys.iter().map(String::as_str).collect();
            if actual_keys != expected_keys {
                errors.push(format!(
                    "questions.semantic_state.criteria ordered keys mismatch: expected \
                     {expected_keys:?}, got {actual_keys:?}"
                ));
                ok = false;
            }
        }
        Err(duplicate_or_parse_error) => {
            errors.push(duplicate_or_parse_error);
            ok = false;
        }
    }
    for (key, value) in criteria_map {
        // R8 P2-4: each criterion description must be a non-empty trimmed
        // string; a non-string value or a blank/whitespace-only label would
        // render an empty choice for the model. The diagnostic carries the
        // exact dotted path including the criteria key.
        if !matches!(value.as_str(), Some(text) if !text.trim().is_empty()) {
            errors.push(format!(
                "questions.semantic_state.criteria.{key} must be a non-empty string"
            ));
            ok = false;
        }
    }

    ok
}

/// R8 P2-4: validate the three question `instructions` prompts in a parsed
/// Jev request. Each must be a non-empty trimmed string: a missing field, a
/// JSON null, a non-string, or a whitespace-only prompt would render an empty
/// question to the model. Pushes one diagnostic per offending path (the
/// message carries the exact dotted `questions.<question>.instructions`
/// path) and returns `false` when at least one prompt is invalid.
fn validate_question_instructions(parsed: &Value, errors: &mut Vec<String>) -> bool {
    let mut ok = true;
    for (pointer_path, field_path) in [
        (
            "/questions/semantic_state/instructions",
            "questions.semantic_state.instructions",
        ),
        (
            "/questions/needs_human/instructions",
            "questions.needs_human.instructions",
        ),
        (
            "/questions/stuck/instructions",
            "questions.stuck.instructions",
        ),
    ] {
        match parsed.pointer(pointer_path).and_then(Value::as_str) {
            Some(text) if !text.trim().is_empty() => {}
            _ => {
                errors.push(format!("{field_path} must be a non-empty string"));
                ok = false;
            }
        }
    }
    ok
}

/// Compare every expected verdict field against the observed one. The
/// `wait_reason` and `ambiguity` comparisons are unconditional [`Option`]
/// equality: an omitted expectation (`None`) must assert that no value was
/// observed. For ambiguity this is tier-correct because the dataset validator
/// (`GoldenDataset::validate`, R11 P2-4) requires every `CaseTier::Jev` case
/// to pin `Some(ambiguity)` and every `CaseTier::Rules` case to omit it (the
/// Rules Certain arm observes `None`, so `None == None` passes); a
/// directly-constructed Jev case with `expected.ambiguity: None` against an
/// `Ambiguous` rules verdict now fails instead of skipping the check.
///
/// Every mismatch except the semantic-state classification is a structural
/// failure; this returns the number of such structural mismatches so the
/// caller can accumulate it on the [`CaseOutcome`]. State drift is already
/// counted by the confusion matrix / accuracy metric.
fn check_expectations(
    case: &GoldenCase,
    predicted_state: SemanticState,
    observed_ambiguity: Option<Ambiguity>,
    observed_wait_reason: Option<WaitReason>,
    predicted_needs_you: bool,
    observed_attention_reason: Option<&str>,
    errors: &mut Vec<String>,
) -> usize {
    let mut structural_failures = 0usize;
    if predicted_state != case.expected.state {
        errors.push(format!(
            "state mismatch: expected {:?}, got {:?}",
            case.expected.state, predicted_state
        ));
    }
    // R11 P2-4: unconditional ambiguity equality (previously an `if let
    // Some(exp_amb)` guard let an omitted Tier-2 expectation skip the
    // comparison entirely).
    if case.expected.ambiguity != observed_ambiguity {
        errors.push(format!(
            "ambiguity mismatch: expected {:?}, got {observed_ambiguity:?}",
            case.expected.ambiguity,
        ));
        structural_failures += 1;
    }
    if case.expected.wait_reason != observed_wait_reason {
        errors.push(format!(
            "wait_reason mismatch: expected {:?}, got {:?}",
            case.expected.wait_reason, observed_wait_reason
        ));
        structural_failures += 1;
    }
    if predicted_needs_you != case.expected.needs_you {
        errors.push(format!(
            "needs_you mismatch: expected {}, got {}",
            case.expected.needs_you, predicted_needs_you
        ));
        structural_failures += 1;
    }
    if let Some(exp_attn) = case.expected.attention_reason.as_deref()
        && observed_attention_reason != Some(exp_attn)
    {
        errors.push(format!(
            "attention_reason mismatch: expected {exp_attn:?}, got {observed_attention_reason:?}"
        ));
        structural_failures += 1;
    }
    structural_failures
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde::ser::{SerializeMap, SerializeSeq};
    use serde::{Deserialize, Serialize};
    use serde_json::Value;
    use spawn_core::observation::{Ambiguity, SemanticState, WaitReason};
    use spawn_core::observe::{
        ExecutionPhase, JudgeInput, RulesVerdict, resolve_model_verdict, rules,
    };
    use spawn_core::screen::ScreenState;
    use spawn_jev::parse_reply;

    use crate::dataset::{CaseTier, ExpectedVerdict, GoldenCase, GoldenDataset};
    use crate::metrics::{CaseStatus, EvalThresholds};

    use super::{
        evaluate_case, evaluate_dataset, parse_criteria_keys_strict, reject_duplicate_json_keys,
        validate_golden_jev_reply, validate_jev_request, validate_no_duplicate_json_keys,
    };

    fn golden_path() -> PathBuf {
        PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../evals/observer/golden_cases.json"
        ))
    }

    fn load_golden() -> GoldenDataset {
        GoldenDataset::load(&golden_path()).expect("golden dataset loads")
    }

    /// A Running prompt input whose serialized wire state contains every
    /// named field the P1-4 check compares.
    fn ambiguous_input() -> JudgeInput {
        JudgeInput {
            agent_id: "agent_eval".into(),
            session_id: "sess_test".into(),
            engine: Some("claude".into()),
            phase: ExecutionPhase::Running,
            open_tools: 0,
            permission_pending: false,
            screen: Some(ScreenState::Ready),
            turn: Some(spawn_core::observe::TurnFact::Stopped),
            task: Some("Coordinate worker fleet".into()),
            screen_tail: Some("Dispatched mission M-12.\n> ".into()),
            ..JudgeInput::default()
        }
    }

    fn ambiguous_parts(case: &GoldenCase) -> (Ambiguity, SemanticState) {
        match rules(&case.input) {
            RulesVerdict::Ambiguous { ambiguity, guess } => (ambiguity, guess),
            RulesVerdict::Certain { state } => {
                panic!("expected an ambiguous rules verdict, got Certain({state:?})")
            }
        }
    }

    fn case_by_id<'a>(dataset: &'a GoldenDataset, id: &str) -> &'a GoldenCase {
        dataset
            .cases
            .iter()
            .find(|case| case.id == id)
            .unwrap_or_else(|| panic!("golden case {id} present"))
    }

    /// Order-preserving JSON tree for request-mutation tests.
    ///
    /// The production `spawn-eval` crate deliberately does NOT enable
    /// `serde_json`'s `preserve_order` feature (it would add
    /// `indexmap`/`hashbrown`/`foldhash`/`equivalent` to `Cargo.lock`, all
    /// absent from the offline gate cache). Without that feature
    /// `serde_json::Map` is a `BTreeMap`, so parsing the canonical request into
    /// a `Value` and re-serializing it alphabetically sorts every object key
    /// — scrambling the wire-order `questions.semantic_state.criteria` contract
    /// that the P1-4 test asserts. This test-only tree keeps object entries
    /// in raw token order and its [`Serialize`] impl writes them back in that
    /// same order, so a targeted mutation leaves the criteria key order (and
    /// every other key order) exactly as the canonical request emitted it.
    #[derive(Debug)]
    enum OrderedJson {
        Null,
        Bool(bool),
        Number(serde_json::Number),
        String(String),
        Array(Vec<OrderedJson>),
        Object(Vec<(String, OrderedJson)>),
    }

    impl<'de> Deserialize<'de> for OrderedJson {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            deserializer.deserialize_any(OrderedJsonVisitor)
        }
    }

    /// Visitor building an [`OrderedJson`] tree while preserving map order.
    struct OrderedJsonVisitor;

    impl<'de> serde::de::Visitor<'de> for OrderedJsonVisitor {
        type Value = OrderedJson;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("any JSON value")
        }

        fn visit_bool<E>(self, value: bool) -> Result<OrderedJson, E> {
            Ok(OrderedJson::Bool(value))
        }

        fn visit_i64<E>(self, value: i64) -> Result<OrderedJson, E> {
            Ok(OrderedJson::Number(value.into()))
        }

        fn visit_u64<E>(self, value: u64) -> Result<OrderedJson, E> {
            Ok(OrderedJson::Number(value.into()))
        }

        fn visit_f64<E>(self, value: f64) -> Result<OrderedJson, E>
        where
            E: serde::de::Error,
        {
            serde_json::Number::from_f64(value)
                .map(OrderedJson::Number)
                .ok_or_else(|| E::custom("non-finite JSON number"))
        }

        fn visit_str<E>(self, value: &str) -> Result<OrderedJson, E> {
            Ok(OrderedJson::String(value.to_owned()))
        }

        fn visit_string<E>(self, value: String) -> Result<OrderedJson, E> {
            Ok(OrderedJson::String(value))
        }

        fn visit_unit<E>(self) -> Result<OrderedJson, E> {
            Ok(OrderedJson::Null)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<OrderedJson, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut items = Vec::new();
            while let Some(item) = seq.next_element::<OrderedJson>()? {
                items.push(item);
            }
            Ok(OrderedJson::Array(items))
        }

        fn visit_map<A>(self, mut map: A) -> Result<OrderedJson, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut entries = Vec::new();
            while let Some(key) = map.next_key::<String>()? {
                let value = map.next_value::<OrderedJson>()?;
                entries.push((key, value));
            }
            Ok(OrderedJson::Object(entries))
        }
    }

    impl Serialize for OrderedJson {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            match self {
                OrderedJson::Null => serializer.serialize_unit(),
                OrderedJson::Bool(value) => serializer.serialize_bool(*value),
                OrderedJson::Number(number) => number.serialize(serializer),
                OrderedJson::String(value) => serializer.serialize_str(value),
                OrderedJson::Array(items) => {
                    let mut seq = serializer.serialize_seq(Some(items.len()))?;
                    for item in items {
                        seq.serialize_element(item)?;
                    }
                    seq.end()
                }
                OrderedJson::Object(entries) => {
                    let mut map = serializer.serialize_map(Some(entries.len()))?;
                    for (key, value) in entries {
                        map.serialize_entry(key, value)?;
                    }
                    map.end()
                }
            }
        }
    }

    /// Parse a canonical request into the order-preserving test tree.
    fn ordered_parse(raw: &str) -> OrderedJson {
        serde_json::from_str(raw).expect("canonical request is valid JSON")
    }

    /// Serialize the order-preserving tree back to compact JSON.
    fn ordered_dump(value: &OrderedJson) -> String {
        serde_json::to_string(value).expect("ordered test tree always serializes")
    }

    /// Set the leaf value at an object-key `path` (each segment names an
    /// existing object key), preserving the insertion order of every object
    /// along the way.
    fn set_ordered_value(node: &mut OrderedJson, path: &[&str], value: OrderedJson) {
        let (key, rest) = path.split_first().expect("mutation path is non-empty");
        let OrderedJson::Object(entries) = node else {
            panic!("expected a JSON object at path segment {key:?}");
        };
        let slot: &mut OrderedJson = &mut entries
            .iter_mut()
            .find(|(entry_key, _)| entry_key == key)
            .unwrap_or_else(|| panic!("expected existing key {key:?}"))
            .1;
        if rest.is_empty() {
            *slot = value;
        } else {
            set_ordered_value(slot, rest, value);
        }
    }

    /// Replace a top-level string field (for example `model`) without
    /// reordering any nested object — in particular the wire-ordered
    /// `questions.semantic_state.criteria`.
    fn replace_top_level_json_field(raw: &str, field: &str, new_value: &str) -> String {
        let mut root = ordered_parse(raw);
        set_ordered_value(
            &mut root,
            &[field],
            OrderedJson::String(new_value.to_owned()),
        );
        ordered_dump(&root)
    }

    /// Mutate `state.task` to `new_task` while preserving exact wire key order.
    fn replace_state_task(raw: &str, new_task: &str) -> String {
        let mut root = ordered_parse(raw);
        set_ordered_value(
            &mut root,
            &["state", "task"],
            OrderedJson::String(new_task.to_owned()),
        );
        ordered_dump(&root)
    }

    /// Swap the first two raw entries of
    /// `questions.semantic_state.criteria` and re-serialize in that swapped
    /// order. Unlike a `serde_json::Map` rebuild (which is a BTreeMap without
    /// `preserve_order` and would sort the keys back), the ordered tree keeps
    /// the swapped insertion order on the wire.
    fn with_reordered_criteria_keys(raw: &str) -> String {
        let mut root = ordered_parse(raw);
        let criteria = {
            let questions = root
                .object_field_mut("questions")
                .expect("questions object exists");
            let semantic_state = questions
                .object_field_mut("semantic_state")
                .expect("questions.semantic_state exists");
            semantic_state
                .object_field_mut("criteria")
                .expect("criteria object exists")
        };
        let OrderedJson::Object(entries) = criteria else {
            panic!("criteria must be a JSON object");
        };
        assert_eq!(entries.len(), SemanticState::ALL.len());
        entries.swap(0, 1);
        ordered_dump(&root)
    }

    /// Remove `questions.semantic_state.criteria` cleanly, preserving the
    /// order of all remaining keys.
    fn without_criteria(raw: &str) -> String {
        let mut root = ordered_parse(raw);
        let semantic_state = root
            .object_field_mut("questions")
            .expect("questions object exists")
            .object_field_mut("semantic_state")
            .expect("questions.semantic_state exists");
        let OrderedJson::Object(entries) = semantic_state else {
            panic!("semantic_state must be a JSON object");
        };
        entries.retain(|(key, _)| key != "criteria");
        ordered_dump(&root)
    }

    /// Replace `questions.semantic_state.criteria` with an empty array (wrong
    /// value type) while preserving every other key order.
    fn with_criteria_as_empty_array(raw: &str) -> String {
        let mut root = ordered_parse(raw);
        let criteria = root
            .object_field_mut("questions")
            .expect("questions object exists")
            .object_field_mut("semantic_state")
            .expect("questions.semantic_state exists")
            .object_field_mut("criteria")
            .expect("criteria object exists");
        *criteria = OrderedJson::Array(Vec::new());
        ordered_dump(&root)
    }

    /// Recursively remove the leaf field named by the first path segment
    /// (the final segment of the caller's path), preserving every remaining
    /// object entry order.
    fn remove_ordered_field(node: &mut OrderedJson, path: &[&str]) {
        let (key, rest) = path.split_first().expect("removal path is non-empty");
        let OrderedJson::Object(entries) = node else {
            panic!("expected a JSON object at path segment {key:?}");
        };
        if rest.is_empty() {
            entries.retain(|(entry_key, _)| entry_key != key);
        } else {
            let child = &mut entries
                .iter_mut()
                .find(|(entry_key, _)| entry_key == key)
                .unwrap_or_else(|| panic!("expected existing parent key {key:?}"))
                .1;
            remove_ordered_field(child, rest);
        }
    }

    /// Remove the leaf field named by `path` from the order-preserving tree,
    /// preserving every remaining key order. Every parent segment must
    /// already exist.
    fn remove_ordered_json_field(raw: &str, path: &[&str]) -> String {
        let mut root = ordered_parse(raw);
        remove_ordered_field(&mut root, path);
        ordered_dump(&root)
    }

    /// Set the leaf field named by `path` to `value` via the order-preserving
    /// tree (the path must already exist).
    fn set_ordered_json_value(raw: &str, path: &[&str], value: OrderedJson) -> String {
        let mut root = ordered_parse(raw);
        set_ordered_value(&mut root, path, value);
        ordered_dump(&root)
    }

    impl OrderedJson {
        /// Return the mutable entry list when this node is an object.
        fn object_entries_mut(&mut self) -> Option<&mut Vec<(String, OrderedJson)>> {
            match self {
                OrderedJson::Object(entries) => Some(entries),
                _ => None,
            }
        }

        /// Return the mutable value of the named object key.
        fn object_field_mut(&mut self, key: &str) -> Option<&mut OrderedJson> {
            self.object_entries_mut()?
                .iter_mut()
                .find(|(entry_key, _)| entry_key == key)
                .map(|(_, value)| value)
        }
    }

    /// P1-1: the request validator accepts any non-empty trimmed model name
    /// (including a custom model and a padded default) and rejects empty or
    /// whitespace-only model strings; it no longer hardcodes `jev-latest`.
    ///
    /// R3 P2-4: the mutation-diff assertion must not assume the production
    /// default is one of the example strings. The default model is read from
    /// the canonical request itself, and the models asserted to change the
    /// serialized document are built to be guaranteed distinct from it.
    #[test]
    fn p1_1_model_is_only_required_to_be_nonempty_trimmed() {
        let input = ambiguous_input();
        let request_json = spawn_jev::build_request(&input);
        let mut errors = Vec::new();
        assert!(
            validate_jev_request(&request_json, &input, &mut errors),
            "canonical request must validate: {errors:?}"
        );

        // Learn the actual default model from the canonical request instead
        // of hardcoding a literal that could equal `spawn_jev::DEFAULT_MODEL`
        // (for example if it ever becomes `"gpt-4o"`).
        let base_value: Value = serde_json::from_str(&request_json).unwrap();
        let default_model = base_value["model"]
            .as_str()
            .expect("default request has string model field");

        // Guaranteed-distinct models derived from the real default: one with
        // a suffix and one padded with surrounding whitespace. Both must
        // mutate the serialized document and still validate. The mutation
        // goes through the order-preserving raw-tree helper so re-serializing
        // the request does not alphabetically sort (and scramble) the
        // wire-ordered criteria keys now that `preserve_order` is off.
        let distinct_model = format!("{default_model}-alt");
        let padded_default = format!("  {default_model}  ");
        assert_ne!(distinct_model, default_model);
        for model in [distinct_model.as_str(), padded_default.as_str()] {
            let mutated = replace_top_level_json_field(&request_json, "model", model);
            assert_ne!(
                mutated, request_json,
                "mutation to {model:?} must change the serialized model field"
            );
            let mut errors = Vec::new();
            assert!(
                validate_jev_request(&mutated, &input, &mut errors),
                "model {model:?} must be accepted: {errors:?}"
            );
        }

        // Representative external model names are accepted too. The
        // serialized-document diff is only asserted when the example actually
        // differs from the production default; if the default ever equals
        // one of these strings, assigning it is a no-op mutation.
        for model in &["custom-model-9", "gpt-4o"] {
            let mutated = replace_top_level_json_field(&request_json, "model", model);
            let mut errors = Vec::new();
            assert!(
                validate_jev_request(&mutated, &input, &mut errors),
                "model {model:?} must be accepted: {errors:?}"
            );
            if *model != default_model {
                assert_ne!(
                    mutated, request_json,
                    "mutation to {model:?} must change the serialized model field"
                );
            }
        }

        for bad in ["", "   ", "\t\n"] {
            // The helper escapes control characters properly instead of
            // corrupting the JSON text, and preserves criteria key order.
            let mutated = replace_top_level_json_field(&request_json, "model", bad);
            let mut errors = Vec::new();
            assert!(
                !validate_jev_request(&mutated, &input, &mut errors),
                "blank model {bad:?} must be rejected"
            );
            assert!(
                errors.iter().any(|error| error.contains("'model'")),
                "expected a model error, got {errors:?}"
            );
        }
    }

    /// P1-4: the validator compares the full wire state, navigates to the
    /// exact criteria path, and enforces the ordered keys inside that object.
    #[test]
    fn p1_4_full_state_and_ordered_criteria_path_are_validated() {
        let input = ambiguous_input();
        let request_json = spawn_jev::build_request(&input);
        let mut errors = Vec::new();
        assert!(
            validate_jev_request(&request_json, &input, &mut errors),
            "canonical request must validate: {errors:?}"
        );

        // A one-field state mutation (task) is caught by the full-state
        // compare. The order-preserving helper keeps the canonical criteria
        // wire order intact, so the ONLY failure here is the state drift.
        let mutated = replace_state_task(&request_json, "changed task");
        let mut errors = Vec::new();
        assert!(!validate_jev_request(&mutated, &input, &mut errors));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("wire state mismatch")),
            "expected wire state mismatch, got {errors:?}"
        );

        // Reordering the first two criteria keys at the exact path fails the
        // ordered-key check even though the same keys/values are present.
        // `with_reordered_criteria_keys` swaps the raw insertion order via the
        // order-preserving tree (a plain `Value`/`Map` rebuild would sort the
        // BTreeMap keys back to alphabetical order without preserve_order).
        let mutated = with_reordered_criteria_keys(&request_json);
        let mut errors = Vec::new();
        assert!(!validate_jev_request(&mutated, &input, &mut errors));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("criteria ordered keys mismatch")),
            "expected criteria order error, got {errors:?}"
        );

        // Missing criteria path.
        let mutated = without_criteria(&request_json);
        let mut errors = Vec::new();
        assert!(!validate_jev_request(&mutated, &input, &mut errors));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("criteria is missing")),
            "expected missing-criteria error, got {errors:?}"
        );

        // Criteria present but not an object.
        let mutated = with_criteria_as_empty_array(&request_json);
        let mut errors = Vec::new();
        assert!(!validate_jev_request(&mutated, &input, &mut errors));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("criteria must be a JSON object")),
            "expected criteria object error, got {errors:?}"
        );
    }

    /// R2 P2-3: the streaming criteria probe returns the canonical ordered
    /// keys for a normal request and rejects a hand-crafted request whose
    /// `questions.semantic_state.criteria` object repeats the key `working`
    /// (lowercase, preserving the surrounding key sequence). `Value` would
    /// silently collapse that duplicate; the raw-stream visitor must not.
    #[test]
    fn r2_p2_3_duplicate_criteria_key_is_rejected_by_streaming_validator() {
        let input = ambiguous_input();
        let request_json = spawn_jev::build_request(&input);
        let keys =
            parse_criteria_keys_strict(&request_json).expect("canonical criteria has unique keys");
        assert_eq!(
            keys,
            SemanticState::ALL
                .iter()
                .map(|state| state.key().to_string())
                .collect::<Vec<_>>()
        );

        // Hand-crafted request: duplicate lowercase "working" inside criteria,
        // with the remaining keys in their canonical order. The state/model
        // fields are intentionally minimal because the duplicate scan runs
        // independently of the full-state comparison.
        let duplicate_request = r#"{
          "model": "jev-latest",
          "state": {},
          "questions": {
            "semantic_state": {
              "type": "choice",
              "instructions": "pick one state",
              "criteria": {
                "working": "agent is making progress",
                "working": "duplicate working key",
                "WAITING": "agent waits for input",
                "BLOCKED": "human action required",
                "COMPLETED": "task finished",
                "UNKNOWN": "state cannot be classified"
              }
            },
            "needs_human": { "type": "noul", "instructions": "needs a human?" },
            "stuck": { "type": "noul", "instructions": "stuck?" }
          }
        }"#;

        let duplicate_keys = parse_criteria_keys_strict(duplicate_request);
        let duplicate_error = duplicate_keys.expect_err("duplicate criteria key must error");
        assert!(
            duplicate_error.contains("duplicate key"),
            "expected a duplicate-key error, got {duplicate_error}"
        );
        assert!(
            duplicate_error.contains("working"),
            "error must name the repeated key 'working', got {duplicate_error}"
        );

        let mut errors = Vec::new();
        assert!(
            !validate_jev_request(duplicate_request, &input, &mut errors),
            "request with duplicate criteria key must be rejected"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("duplicate key") && error.contains("working")),
            "validate_jev_request must surface the duplicate key, got {errors:?}"
        );
    }

    /// R2 P2-3: a duplicate of the canonical uppercase `WORKING` key is also
    /// rejected even though the collapsed `Value` would still show five keys.
    #[test]
    fn r2_p2_3_duplicate_canonical_working_key_is_rejected() {
        let input = ambiguous_input();
        let request_json = spawn_jev::build_request(&input);
        // Inject a second `"WORKING"` entry immediately after the criteria
        // object's opening brace, producing two adjacent WORKING keys.
        let marker = "\"criteria\":{";
        let position = request_json.find(marker).expect("criteria object present");
        let insert_at = position + marker.len();
        let duplicate = format!(
            "{}\"WORKING\":\"duplicate working\",{}",
            &request_json[..insert_at],
            &request_json[insert_at..]
        );
        assert!(duplicate.contains("\"WORKING\""), "mutation present");

        let mut errors = Vec::new();
        assert!(
            !validate_jev_request(&duplicate, &input, &mut errors),
            "duplicate canonical WORKING key must fail validation"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("duplicate key") && error.contains("WORKING")),
            "expected duplicate WORKING error, got {errors:?}"
        );
    }

    /// R6 P2-4: the whole-request raw scan rejects duplicate keys anywhere in
    /// the request — repeated top-level `model` and `state`, a repeated
    /// `needs_human` at its real `questions` path (and a top-level
    /// `needs_human`), plus a Unicode-escaped spelling that collides after
    /// key decoding. The collapsing `serde_json::Value` parse would otherwise
    /// keep only the last copy and let conflicting requests through.
    #[test]
    fn r6_p2_4_duplicate_request_keys_anywhere_are_rejected() {
        let input = ambiguous_input();
        let canonical = spawn_jev::build_request(&input);
        validate_no_duplicate_json_keys(&canonical)
            .expect("canonical build_request output has unique keys at every level");

        // (raw request JSON, dotted path the walker must name) pairs.
        let cases: [(&str, &str); 4] = [
            (
                r#"{"model":"jev-latest","model":"conflicting-model","state":{}}"#,
                "model",
            ),
            (
                r#"{"model":"jev-latest","state":{"task":"a"},"state":{"task":"b"}}"#,
                "state",
            ),
            (
                r#"{"model":"jev-latest","state":{},"questions":{"needs_human":{"type":"noul"},"needs_human":{"type":"noul"}}}"#,
                "questions.needs_human",
            ),
            (
                r#"{"model":"jev-latest","needs_human":{"type":"noul"},"needs_human":{"type":"noul"}}"#,
                "needs_human",
            ),
        ];
        for (raw, path_fragment) in cases {
            let scan_error = validate_no_duplicate_json_keys(raw)
                .expect_err("streaming scan must detect the repeated key");
            assert!(
                scan_error.contains("duplicate JSON key"),
                "scan error must describe a duplicate key, got {scan_error}"
            );
            assert!(
                scan_error.contains(path_fragment),
                "scan error must name path {path_fragment}, got {scan_error}"
            );

            let mut errors = Vec::new();
            assert!(
                !validate_jev_request(raw, &input, &mut errors),
                "request with duplicate {path_fragment} must be rejected: {raw}"
            );
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains("duplicate key") && error.contains(path_fragment)),
                "validator diagnostic must carry the duplicate path {path_fragment}: {errors:?}"
            );
        }

        // A literal `model` key and the same key written with a Unicode escape
        // for `m` (U+006D) collide after the deserializer decodes the escape.
        // Build the escape at runtime from ASCII 92 so the fixture source
        // cannot have the escape decoded by an editing layer.
        let backslash = char::from(92);
        let escaped_m = format!("{backslash}u{:04x}", u32::from(b'm'));
        let escaped_duplicate = format!(r#"{{"model":"first", "{escaped_m}odel":"second"}}"#);
        assert!(
            escaped_duplicate.contains(&escaped_m),
            "fixture must carry the raw escape {escaped_m:?}: {escaped_duplicate}"
        );
        let collapsed: Value = serde_json::from_str(&escaped_duplicate)
            .expect("escaped duplicate fixture is valid JSON");
        assert_eq!(
            collapsed["model"].as_str(),
            Some("second"),
            "a plain Value parse collapses the duplicate to the last value"
        );

        let mut errors = Vec::new();
        assert!(
            !validate_jev_request(&escaped_duplicate, &input, &mut errors),
            "Unicode-escaped duplicate model key must be rejected"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("duplicate key") && error.contains("path 'model'")),
            "escaped duplicate must be reported at path model, got {errors:?}"
        );
    }

    /// R8 P2-4: all three question `instructions` fields must be non-empty
    /// trimmed strings. Missing, JSON-null, and whitespace-only prompts are
    /// each rejected with a diagnostic naming the exact
    /// `questions.<question>.instructions` path. The mutations go through the
    /// order-preserving tree so the canonical criteria wire order and the
    /// full `state` comparison stay intact and the instructions defect is
    /// the only failure.
    #[test]
    fn r8_p2_4_missing_null_or_blank_question_instructions_rejected() {
        let input = ambiguous_input();
        let canonical = spawn_jev::build_request(&input);
        let mut canonical_errors = Vec::new();
        assert!(
            validate_jev_request(&canonical, &input, &mut canonical_errors),
            "canonical request must validate: {canonical_errors:?}"
        );

        let cases: [(&str, String, &str); 4] = [
            (
                "missing questions.stuck.instructions",
                remove_ordered_json_field(&canonical, &["questions", "stuck", "instructions"]),
                "questions.stuck.instructions",
            ),
            (
                "null questions.stuck.instructions",
                set_ordered_json_value(
                    &canonical,
                    &["questions", "stuck", "instructions"],
                    OrderedJson::Null,
                ),
                "questions.stuck.instructions",
            ),
            (
                "whitespace questions.needs_human.instructions",
                set_ordered_json_value(
                    &canonical,
                    &["questions", "needs_human", "instructions"],
                    OrderedJson::String("   \t ".to_owned()),
                ),
                "questions.needs_human.instructions",
            ),
            (
                "missing questions.semantic_state.instructions",
                remove_ordered_json_field(
                    &canonical,
                    &["questions", "semantic_state", "instructions"],
                ),
                "questions.semantic_state.instructions",
            ),
        ];

        for (label, mutated, expected_path) in cases {
            // The mutation must actually be present in the serialized wire
            // text (the null/blank cases especially must not collapse).
            let mut errors = Vec::new();
            assert!(
                !validate_jev_request(&mutated, &input, &mut errors),
                "{label} must be rejected"
            );
            assert!(
                errors.iter().any(|error| error.contains(expected_path)
                    && error.contains("must be a non-empty string")),
                "{label}: expected an error naming {expected_path} and the non-empty \
                 requirement, got {errors:?}"
            );
        }
    }

    /// R8 P2-4: a criteria description that is only whitespace is a blank
    /// option label and must be rejected with the exact dotted path
    /// `questions.semantic_state.criteria.WORKING` (including the key).
    #[test]
    fn r8_p2_4_blank_criteria_description_rejected() {
        let input = ambiguous_input();
        let canonical = spawn_jev::build_request(&input);
        let mutated = set_ordered_json_value(
            &canonical,
            &["questions", "semantic_state", "criteria", "WORKING"],
            OrderedJson::String("   ".to_owned()),
        );
        assert!(
            mutated.contains(r#""WORKING":"   ""#),
            "mutation must carry the blank WORKING description: {mutated}"
        );

        let mut errors = Vec::new();
        assert!(
            !validate_jev_request(&mutated, &input, &mut errors),
            "a whitespace-only WORKING criterion must be rejected"
        );
        assert!(
            errors.iter().any(
                |error| error.contains("questions.semantic_state.criteria.WORKING")
                    && error.contains("must be a non-empty string")
            ),
            "error must name questions.semantic_state.criteria.WORKING, got {errors:?}"
        );

        // A padded but non-blank description still validates (trim check is
        // emptiness only; surrounding whitespace is allowed).
        let padded = set_ordered_json_value(
            &canonical,
            &["questions", "semantic_state", "criteria", "WORKING"],
            OrderedJson::String("  the agent is working  ".to_owned()),
        );
        let mut padded_errors = Vec::new();
        assert!(
            validate_jev_request(&padded, &input, &mut padded_errors),
            "a non-blank padded criterion must be accepted: {padded_errors:?}"
        );
    }

    /// P2-1: every one of the 21 captured Tier-2 replies passes the strict
    /// completeness validator.
    #[test]
    fn p2_1_strict_validator_accepts_all_captured_replies() {
        let dataset = load_golden();
        let mut checked = 0;
        for case in &dataset.cases {
            if case.tier != CaseTier::Jev {
                continue;
            }
            let body = case
                .jev_reply
                .as_deref()
                .unwrap_or_else(|| panic!("{} has a reply", case.id));
            let mut errors = Vec::new();
            assert!(
                validate_golden_jev_reply(body, &mut errors),
                "{} must be complete: {errors:?}",
                case.id
            );
            checked += 1;
        }
        assert_eq!(checked, 21, "the dataset carries 21 Tier-2 replies");
    }

    /// P2-1: incomplete or mistyped replies are rejected rather than silently
    /// replayed as clamped guesses.
    #[test]
    fn p2_1_strict_validator_rejects_incomplete_replies() {
        let good = r#"{"answers":{"semantic_state":{"choice":"WAITING","confidence":0.9,"probabilities":{"WORKING":0.1,"WAITING":0.9}},"needs_human":{"noul":0.1},"stuck":{"noul":0.0}}}"#;
        let mut errors = Vec::new();
        assert!(
            validate_golden_jev_reply(good, &mut errors),
            "canonical complete reply passes: {errors:?}"
        );

        let bad_replies = [
            // Missing needs_human answer.
            r#"{"answers":{"semantic_state":{"choice":"WAITING","confidence":0.9},"stuck":{"noul":0.1}}}"#,
            // Missing stuck answer.
            r#"{"answers":{"semantic_state":{"choice":"WAITING","confidence":0.9},"needs_human":{"noul":0.1}}}"#,
            // Missing semantic_state answer.
            r#"{"answers":{"needs_human":{"noul":0.1},"stuck":{"noul":0.1}}}"#,
            // Unknown state choice.
            r#"{"answers":{"semantic_state":{"choice":"MAYBE","confidence":0.9},"needs_human":{"noul":0.1},"stuck":{"noul":0.1}}}"#,
            // Confidence above 1.
            r#"{"answers":{"semantic_state":{"choice":"WAITING","confidence":2.0},"needs_human":{"noul":0.1},"stuck":{"noul":0.1}}}"#,
            // Confidence missing.
            r#"{"answers":{"semantic_state":{"choice":"WAITING"},"needs_human":{"noul":0.1},"stuck":{"noul":0.1}}}"#,
            // noul above 1.
            r#"{"answers":{"semantic_state":{"choice":"WAITING","confidence":0.9},"needs_human":{"noul":1.5},"stuck":{"noul":0.1}}}"#,
            // noul wrong type (boolean instead of probability number).
            r#"{"answers":{"semantic_state":{"choice":"WAITING","confidence":0.9},"needs_human":{"noul":true},"stuck":{"noul":0.1}}}"#,
            // State answer with neither choice nor probabilities.
            r#"{"answers":{"semantic_state":{"confidence":0.9},"needs_human":{"noul":0.1},"stuck":{"noul":0.1}}}"#,
            // Probability entry with an unknown state key.
            r#"{"answers":{"semantic_state":{"confidence":0.9,"probabilities":{"BOGUS":0.5,"WAITING":0.5}},"needs_human":{"noul":0.1},"stuck":{"noul":0.1}}}"#,
        ];
        for (index, body) in bad_replies.iter().enumerate() {
            let mut errors = Vec::new();
            assert!(
                !validate_golden_jev_reply(body, &mut errors),
                "incomplete reply #{index} must be rejected"
            );
            assert!(
                !errors.is_empty(),
                "incomplete reply #{index} must explain itself"
            );
        }
    }

    /// R5 P2-6: duplicate JSON keys in a raw `jev_reply` are rejected by the
    /// streaming walker (and hence by `validate_golden_jev_reply`) even
    /// though `serde_json::Value` and `spawn_jev::parse_reply` collapse
    /// duplicates to the last value. Covers a repeated probability key, a
    /// Unicode-escaped spelling of the same key, and a repeated top-level
    /// `answers` object.
    #[test]
    fn r5_p2_6_duplicate_jev_reply_keys_are_rejected() {
        // 1. Duplicate probability key (the finding's `WORKING` pair). The
        //    duplicate scan runs before shape validation, so the out-of-range
        //    `9.9` values are irrelevant; the repeated key is the defect.
        let duplicate_probability = r#"{"WORKING": 9.9, "WORKING": 0.9}"#;
        let duplicate_error = reject_duplicate_json_keys(duplicate_probability)
            .expect_err("the streaming walker must detect the repeated WORKING key");
        assert!(
            duplicate_error.contains("duplicate JSON key"),
            "error must say duplicate JSON key, got {duplicate_error}"
        );
        assert!(
            duplicate_error.contains("path 'WORKING'") && duplicate_error.contains("key 'WORKING'"),
            "error must name the path and key, got {duplicate_error}"
        );
        let mut errors = Vec::new();
        assert!(
            !validate_golden_jev_reply(duplicate_probability, &mut errors),
            "a reply with a duplicate WORKING key must be rejected"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("duplicate JSON key") && error.contains("WORKING")),
            "validator must surface the duplicate key, got {errors:?}"
        );

        // 2. A Unicode-escaped duplicate collides after the deserializer
        //    decodes the escape for `W` (U+0057): the literal key
        //    `WORKING` and the escaped spelling of the same key are equal.
        //    Build the six-character escape (`\` + `u0057`) at runtime from
        //    ASCII 92 so the fixture is unambiguous in source.
        let backslash = char::from(92);
        let escaped_w = format!("{backslash}u{:04x}", u32::from(b'W'));
        let escaped_duplicate = format!(r#"{{"WORKING": 9.9, "{escaped_w}ORKING": 0.9}}"#);
        assert!(
            escaped_duplicate.contains(&escaped_w),
            "test fixture must carry the raw Unicode escape {escaped_w:?}: {escaped_duplicate}"
        );
        // The escape is valid JSON and decodes to the same `WORKING` key; a
        // plain `Value` parse collapses the duplicate (last wins), which is
        // exactly the blind spot the streaming walker closes.
        let collapsed: Value =
            serde_json::from_str(&escaped_duplicate).expect("escaped fixture is valid JSON");
        assert!(
            collapsed.get("WORKING").is_some(),
            "the Unicode escape must decode to WORKING: {collapsed}"
        );
        let escaped_error = reject_duplicate_json_keys(&escaped_duplicate)
            .expect_err("escaped duplicate key must collide after unescaping");
        assert!(
            escaped_error.contains("WORKING"),
            "escaped key must be reported as the decoded WORKING, got {escaped_error}"
        );
        let mut errors = Vec::new();
        assert!(
            !validate_golden_jev_reply(&escaped_duplicate, &mut errors),
            "Unicode-escaped duplicate key must be rejected"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("duplicate JSON key") && error.contains("WORKING")),
            "escaped duplicate must surface as WORKING, got {errors:?}"
        );

        // 3. Duplicate top-level `answers` key; the second copy carries a
        //    `stuck` answer missing `noul` (bad/valid mix). The duplicate
        //    scan must reject at the `answers` path before shape checks.
        let duplicate_answers = r#"{
          "answers": {
            "semantic_state": {"choice": "WAITING", "confidence": 0.9},
            "needs_human": {"noul": 0.1},
            "stuck": {"noul": 0.0}
          },
          "answers": {
            "semantic_state": {"choice": "WAITING", "confidence": 0.9},
            "needs_human": {"noul": 0.1},
            "stuck": {}
          }
        }"#;
        let answers_error = reject_duplicate_json_keys(duplicate_answers)
            .expect_err("duplicate top-level answers key must be detected");
        assert!(
            answers_error.contains("path 'answers'"),
            "duplicate answers must be reported at path answers, got {answers_error}"
        );
        let mut errors = Vec::new();
        assert!(
            !validate_golden_jev_reply(duplicate_answers, &mut errors),
            "duplicate answers key must be rejected"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("duplicate JSON key") && error.contains("answers")),
            "validator must surface the duplicate answers key, got {errors:?}"
        );

        // A canonical complete reply with unique keys passes the walker and
        // the full strict validator.
        let good = r#"{"answers":{"semantic_state":{"choice":"WAITING","confidence":0.9,"probabilities":{"WORKING":0.1,"WAITING":0.9}},"needs_human":{"noul":0.1},"stuck":{"noul":0.0}}}"#;
        reject_duplicate_json_keys(good).expect("unique-key reply walks cleanly");
        let mut errors = Vec::new();
        assert!(
            validate_golden_jev_reply(good, &mut errors),
            "canonical complete reply must still pass: {errors:?}"
        );
    }

    /// R5 P2-6: a duplicate key nested deep inside
    /// `answers.semantic_state.probabilities` is reported with the full
    /// dotted path (the exact Codex attack shape).
    #[test]
    fn r5_p2_6_duplicate_nested_probability_key_reports_full_path() {
        let nested_duplicate = r#"{
          "answers": {
            "semantic_state": {
              "choice": "WAITING",
              "confidence": 0.9,
              "probabilities": {
                "WORKING": 9.9,
                "WORKING": 0.9,
                "WAITING": 0.9
              }
            },
            "needs_human": {"noul": 0.1},
            "stuck": {"noul": 0.0}
          }
        }"#;
        let error = reject_duplicate_json_keys(nested_duplicate)
            .expect_err("nested duplicate WORKING must be detected");
        assert!(
            error.contains("answers.semantic_state.probabilities.WORKING"),
            "error must carry the full dotted path, got {error}"
        );
        let mut errors = Vec::new();
        assert!(!validate_golden_jev_reply(nested_duplicate, &mut errors));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("answers.semantic_state.probabilities.WORKING")),
            "validator error must name the full path, got {errors:?}"
        );
    }

    /// R2 P2-4: a probabilities-only golden reply whose weights are all zero
    /// carries no positive mass and must be rejected; a reply with any
    /// positive finite known-state weight passes the completeness check.
    #[test]
    fn r2_p2_4_zero_mass_probabilities_only_reply_is_rejected() {
        let all_zero = r#"{"answers":{"semantic_state":{"confidence":0.80,"probabilities":{"WORKING":0.0,"WAITING":0.0,"BLOCKED":0.0,"COMPLETED":0.0,"UNKNOWN":0.0}},"needs_human":{"noul":0.40},"stuck":{"noul":0.10}}}"#;
        let mut errors = Vec::new();
        assert!(
            !validate_golden_jev_reply(all_zero, &mut errors),
            "all-zero probabilities-only reply must be rejected"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("positive finite probability mass")),
            "expected a positive-mass error, got {errors:?}"
        );

        // A tiny but strictly positive mass is accepted by the completeness
        // validator (normalization/argmax stays in the lenient parser).
        let positive_mass = r#"{"answers":{"semantic_state":{"confidence":0.80,"probabilities":{"WORKING":0.0,"WAITING":0.0,"BLOCKED":0.0,"COMPLETED":0.0,"UNKNOWN":0.01}},"needs_human":{"noul":0.40},"stuck":{"noul":0.10}}}"#;
        let mut errors = Vec::new();
        assert!(
            validate_golden_jev_reply(positive_mass, &mut errors),
            "positive-mass probabilities-only reply must pass: {errors:?}"
        );

        // The captured line-698 shape (positive distributed mass) stays
        // accepted by the strict validator.
        let captured = r#"{"answers":{"semantic_state":{"confidence":0.80,"probabilities":{"WORKING":0.0,"WAITING":0.0,"BLOCKED":0.15,"COMPLETED":0.05,"UNKNOWN":0.80}},"needs_human":{"noul":0.40},"stuck":{"noul":0.10}}}"#;
        let mut errors = Vec::new();
        assert!(
            validate_golden_jev_reply(captured, &mut errors),
            "captured probabilities-only fixture must keep passing: {errors:?}"
        );
    }

    /// P2-2 + P1-3 end-to-end over the whole curated dataset: every case's
    /// observed wait reason equals the expected `Option<WaitReason>` exactly,
    /// and every case passes all assertions.
    #[test]
    fn p2_2_all_golden_wait_reasons_match_exact_option_equality() {
        let dataset = load_golden();
        assert_eq!(dataset.cases.len(), 35);
        for case in &dataset.cases {
            let outcome = evaluate_case(case);
            assert_eq!(
                outcome.observed_wait_reason, case.expected.wait_reason,
                "{}: wait reason drift (errors={:?})",
                case.id, outcome.errors
            );
            assert_eq!(
                outcome.status,
                CaseStatus::Passed,
                "{} must pass: {:?}",
                case.id,
                outcome.errors
            );
        }
    }

    /// P2-2 targeted: the line-470-style permission case with an omitted
    /// `wait_reason` expectation (`None`) must FAIL strict equality against the
    /// observed `WaitingForUserPermission`; adding the exact expected value
    /// makes it pass.
    #[test]
    fn p2_2_omitted_wait_reason_expects_none_strictly() {
        let permission_case = |expected_wait: Option<WaitReason>| GoldenCase {
            id: "synthetic_permission_pending".into(),
            description: "permission prompt with one open tool".into(),
            tier: CaseTier::Rules,
            input: JudgeInput {
                phase: ExecutionPhase::Running,
                open_tools: 1,
                permission_pending: true,
                ..JudgeInput::default()
            },
            jev_reply: None,
            human_reply: None,
            expected: ExpectedVerdict {
                state: SemanticState::Blocked,
                ambiguity: None,
                wait_reason: expected_wait,
                needs_you: true,
                attention_reason: Some("permission".into()),
            },
        };

        let omitted = evaluate_case(&permission_case(None));
        assert_eq!(omitted.predicted_state, SemanticState::Blocked);
        assert_eq!(
            omitted.observed_wait_reason,
            Some(WaitReason::WaitingForUserPermission)
        );
        assert!(
            omitted
                .errors
                .iter()
                .any(|error| error.contains("wait_reason mismatch: expected None")),
            "expected strict None mismatch, got {:?}",
            omitted.errors
        );
        assert_eq!(omitted.status, CaseStatus::Failed);

        let exact = evaluate_case(&permission_case(Some(WaitReason::WaitingForUserPermission)));
        assert!(
            exact.errors.is_empty(),
            "exact expectation passes: {:?}",
            exact.errors
        );
        assert_eq!(exact.status, CaseStatus::Passed);
    }

    /// R2 P2-1: even when all four aggregate metrics are exactly `1.0`, a
    /// `wait_reason` structural mismatch sets `structural_failures > 0` and
    /// makes `meets_thresholds` return false — including with every
    /// `--min-*` floor relaxed to zero. This is the regression for the R2
    /// finding where a wait-reason drift could exit 0 under
    /// `--min-accuracy 1.0`.
    #[test]
    fn r2_p2_1_wait_reason_drift_fails_gate_despite_perfect_metrics() {
        // Same permission input as `p2_2_omitted_wait_reason_expects_none_strictly`:
        // the production helper derives `WaitingForUserPermission`.
        let drifted = GoldenCase {
            id: "synthetic_wait_reason_drift".into(),
            description: "state and attention match; only the wait reason drifts".into(),
            tier: CaseTier::Rules,
            input: JudgeInput {
                phase: ExecutionPhase::Running,
                open_tools: 1,
                permission_pending: true,
                ..JudgeInput::default()
            },
            jev_reply: None,
            human_reply: None,
            expected: ExpectedVerdict {
                state: SemanticState::Blocked,
                ambiguity: None,
                // Deliberately assert a different structured wait reason.
                wait_reason: Some(WaitReason::JudgeUnavailable),
                needs_you: true,
                attention_reason: Some("permission".into()),
            },
        };

        let outcome = evaluate_case(&drifted);
        assert_eq!(outcome.predicted_state, SemanticState::Blocked);
        assert_eq!(
            outcome.observed_wait_reason,
            Some(WaitReason::WaitingForUserPermission)
        );
        assert_eq!(outcome.structural_failures, 1);
        assert!(
            outcome
                .errors
                .iter()
                .any(|error| error.contains("wait_reason mismatch")),
            "expected a wait_reason mismatch error, got {:?}",
            outcome.errors
        );
        assert_eq!(outcome.status, CaseStatus::Failed);

        let dataset = GoldenDataset {
            version: 1,
            cases: vec![drifted],
        };
        let report = evaluate_dataset(&dataset);

        // All four aggregate metrics are perfect: the single state pair is
        // diagonal (accuracy 1.0) and the single needs_you pair is
        // (expected=true, predicted=true) -> P=R=F1=1.0.
        assert_eq!(report.total_cases, 1);
        assert!((report.accuracy - 1.0).abs() < f64::EPSILON);
        assert_eq!(report.needs_you.tp, 1);
        assert_eq!(report.needs_you.fp, 0);
        assert_eq!(report.needs_you.fn_count, 0);
        assert!((report.needs_you.precision() - 1.0).abs() < f64::EPSILON);
        assert!((report.needs_you.recall() - 1.0).abs() < f64::EPSILON);
        assert!((report.needs_you.f1() - 1.0).abs() < f64::EPSILON);
        // Rules tier contributes no wire-contract failures.
        assert_eq!(report.contract.failures.len(), 0);

        assert_eq!(report.structural_failures, 1);
        assert!(!report.meets_thresholds(&EvalThresholds::default()));

        // Relaxing every aggregate floor (the equivalent of passing
        // --min-accuracy/--min-precision/... 0.0) cannot bypass the
        // unconditional structural gate.
        let all_floors_zero = EvalThresholds {
            min_accuracy: 0.0,
            min_precision: 0.0,
            min_recall: 0.0,
            min_f1: 0.0,
            max_contract_failures: 0,
        };
        assert!(!report.meets_thresholds(&all_floors_zero));
    }

    /// P1-3: the Tier-2 runner outcome is literally the shared
    /// `spawn_core::observe::resolve_model_verdict` result for the same input,
    /// covering perpetual folding, the trailing HUMAN override and the
    /// quiet-live `None` wait reason.
    #[test]
    fn p1_3_tier2_outcomes_come_from_shared_helper() {
        let dataset = load_golden();

        let perpetual = case_by_id(
            &dataset,
            "tier2_perpetual_supervisor_completed_folds_waiting",
        );
        let outcome = evaluate_case(perpetual);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.predicted_state, SemanticState::Waiting);
        assert_eq!(
            outcome.observed_wait_reason,
            Some(WaitReason::WaitingForUserInput)
        );
        let (ambiguity, guess) = ambiguous_parts(perpetual);
        let raw = parse_reply(perpetual.jev_reply.as_deref().unwrap()).unwrap();
        let mut helper_input = perpetual.input.clone();
        helper_input.ambiguity = Some(ambiguity);
        helper_input.reply = perpetual.human_reply.clone();
        let verdict = resolve_model_verdict(&helper_input, ambiguity, guess, &raw);
        assert_eq!(verdict.state, outcome.predicted_state);
        assert_eq!(verdict.wait_reason, outcome.observed_wait_reason);
        assert_eq!(verdict.attention, outcome.predicted_needs_you);
        assert_eq!(verdict.attention_reason, outcome.observed_attention_reason);

        let human = case_by_id(&dataset, "tier2_human_question_trailing_override");
        let outcome = evaluate_case(human);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(
            outcome.observed_attention_reason.as_deref(),
            Some("human_question")
        );
        assert!(outcome.predicted_needs_you);
        let (ambiguity, guess) = ambiguous_parts(human);
        let raw = parse_reply(human.jev_reply.as_deref().unwrap()).unwrap();
        let mut helper_input = human.input.clone();
        helper_input.ambiguity = Some(ambiguity);
        helper_input.reply = human.human_reply.clone();
        let verdict = resolve_model_verdict(&helper_input, ambiguity, guess, &raw);
        assert_eq!(
            verdict.human_question.as_deref(),
            Some("Should I apply the destructive column drop?")
        );
        assert_eq!(verdict.state, outcome.predicted_state);
        assert_eq!(verdict.wait_reason, outcome.observed_wait_reason);
        assert_eq!(verdict.attention_reason, outcome.observed_attention_reason);

        let quiet = case_by_id(&dataset, "tier2_quiet_live_stale_screen_waiting");
        let outcome = evaluate_case(quiet);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.observed_wait_reason, None);
        let (ambiguity, guess) = ambiguous_parts(quiet);
        let raw = parse_reply(quiet.jev_reply.as_deref().unwrap()).unwrap();
        let mut helper_input = quiet.input.clone();
        helper_input.ambiguity = Some(ambiguity);
        helper_input.reply = quiet.human_reply.clone();
        let verdict = resolve_model_verdict(&helper_input, ambiguity, guess, &raw);
        assert_eq!(verdict.wait_reason, None);
        assert_eq!(verdict.state, outcome.predicted_state);
    }

    /// R3 P2-5: a `(CaseTier::Jev, RulesVerdict::Certain)` fixture is a
    /// structural tier mismatch (contract fails, one structural failure and
    /// a recorded error), but its predicted state, wait reason, attention
    /// flag and attention reason must be populated from the shared
    /// `spawn_core::observe::resolve_certain_verdict` helper — the same
    /// derivation `Observer::certain` uses — rather than a hardcoded
    /// approximation. The `(Rules, Certain)` arm is covered by the curated
    /// golden cases plus the spawn-core parity test; this exercises the
    /// previously-drifted Jev-Certain arm directly.
    #[test]
    fn r3_p2_5_jev_certain_arm_uses_shared_certain_verdict() {
        use spawn_core::event::EndCause;
        use spawn_core::observe::resolve_certain_verdict;

        let jev_certain = |id: &'static str,
                           input: &JudgeInput,
                           expected_reason: Option<&'static str>| {
            let wait_reason = resolve_certain_verdict(SemanticState::Blocked, input).wait_reason;
            GoldenCase {
                id: id.into(),
                description: "Jev-tier fixture whose rules verdict is Certain".into(),
                tier: CaseTier::Jev,
                input: input.clone(),
                jev_reply: None,
                human_reply: None,
                expected: ExpectedVerdict {
                    state: SemanticState::Blocked,
                    ambiguity: None,
                    wait_reason,
                    needs_you: true,
                    attention_reason: expected_reason.map(str::to_string),
                },
            }
        };

        // 1. EndStalled -> Blocked with the `end_stalled` reason and no
        //    structured wait reason on a default input.
        let stalled_input = JudgeInput {
            phase: ExecutionPhase::EndStalled(EndCause::Stopped),
            ..JudgeInput::default()
        };
        let stalled = jev_certain(
            "synthetic_jev_certain_end_stalled",
            &stalled_input,
            Some("end_stalled"),
        );
        let outcome = evaluate_case(&stalled);
        let helper = resolve_certain_verdict(SemanticState::Blocked, &stalled_input);
        assert_eq!(outcome.predicted_state, helper.state);
        assert_eq!(outcome.observed_wait_reason, helper.wait_reason);
        assert_eq!(outcome.predicted_needs_you, helper.attention);
        assert_eq!(outcome.observed_attention_reason, helper.attention_reason);
        assert_eq!(
            outcome.observed_attention_reason.as_deref(),
            Some("end_stalled")
        );
        assert!(
            !outcome.contract_ok,
            "Jev-tier Certain is a contract mismatch"
        );
        assert_eq!(
            outcome.structural_failures, 1,
            "only the tier-shape arm counts"
        );
        assert!(
            outcome
                .errors
                .iter()
                .any(|error| error.contains("expected RulesVerdict::Ambiguous for Tier-2 replay")),
            "expected the tier-shape error, got {:?}",
            outcome.errors
        );
        assert_eq!(outcome.status, CaseStatus::Failed);

        // 2. Live permission dialog -> Blocked with `permission` and the
        //    structured WaitingForUserPermission reason.
        let permission_input = JudgeInput {
            phase: ExecutionPhase::Running,
            open_tools: 1,
            permission_pending: true,
            ..JudgeInput::default()
        };
        let permission = jev_certain(
            "synthetic_jev_certain_permission",
            &permission_input,
            Some("permission"),
        );
        let outcome = evaluate_case(&permission);
        let helper = resolve_certain_verdict(SemanticState::Blocked, &permission_input);
        assert_eq!(outcome.predicted_state, SemanticState::Blocked);
        assert_eq!(
            outcome.observed_wait_reason,
            Some(WaitReason::WaitingForUserPermission)
        );
        assert!(outcome.predicted_needs_you);
        assert_eq!(
            outcome.observed_attention_reason.as_deref(),
            Some("permission")
        );
        assert_eq!(outcome.observed_wait_reason, helper.wait_reason);
        assert_eq!(outcome.predicted_needs_you, helper.attention);
        assert_eq!(outcome.observed_attention_reason, helper.attention_reason);
        assert!(!outcome.contract_ok);
        assert_eq!(outcome.structural_failures, 1);
        assert_eq!(outcome.status, CaseStatus::Failed);
    }

    /// Build the R4 P2-5 fixture: a Tier-2 case whose reply is complete
    /// except `answers.stuck.noul` (exactly one wire-contract defect), with
    /// every expectation field derived from the resolved verdict except
    /// `state`, which is deliberately set to a different state (one
    /// expectation drift).
    fn r4_stuck_noul_plus_state_mismatch_case() -> GoldenCase {
        let input = ambiguous_input();
        let (ambiguity, guess) = match rules(&input) {
            RulesVerdict::Ambiguous { ambiguity, guess } => (ambiguity, guess),
            RulesVerdict::Certain { state } => {
                panic!("ambiguous_input must be Ambiguous, got Certain({state:?})")
            }
        };

        let reply_body = r#"{
          "answers": {
            "semantic_state": {
              "choice": "WAITING",
              "confidence": 0.9,
              "probabilities": {"WORKING": 0.1, "WAITING": 0.9}
            },
            "needs_human": {"noul": 0.1},
            "stuck": {}
          }
        }"#;

        // The lenient parser tolerates the missing `stuck.noul`; the strict
        // shape validator is what records the contract defect.
        let raw = parse_reply(reply_body).expect("lenient parser tolerates missing stuck.noul");
        let mut helper_input = input.clone();
        helper_input.ambiguity = Some(ambiguity);
        let verdict = resolve_model_verdict(&helper_input, ambiguity, guess, &raw);
        let wrong_state = SemanticState::ALL
            .iter()
            .copied()
            .find(|state| *state != verdict.state)
            .expect("a state different from the resolved one exists");

        GoldenCase {
            id: "r4_p2_5_stuck_noul_plus_state_mismatch".into(),
            description: "one missing stuck.noul contract defect plus one state expectation drift"
                .into(),
            tier: CaseTier::Jev,
            input,
            jev_reply: Some(reply_body.to_string()),
            human_reply: None,
            expected: ExpectedVerdict {
                state: wrong_state,
                ambiguity: Some(ambiguity),
                wait_reason: verdict.wait_reason,
                needs_you: verdict.attention,
                attention_reason: verdict.attention_reason,
            },
        }
    }

    /// R4 P2-5: a Tier-2 case with exactly one wire-contract defect (a missing
    /// `answers.stuck.noul` field) AND one expected-state mismatch must keep
    /// the two diagnostic classes separate. `contract_errors` and
    /// `report.contract.failures` contain only the single wire defect, while
    /// `CaseOutcome::errors` retains both messages. The contract budget then
    /// tolerates the one real contract failure at `max_contract_failures: 1`
    /// despite the expectation mismatch, and the strict budget `0` still
    /// rejects the run. Before the fix `evaluate_dataset` pushed every
    /// `outcome.errors` (including the state mismatch) into
    /// `contract.failures`, so the expectation error consumed the contract
    /// budget alongside `stuck.noul`.
    #[test]
    fn r4_p2_5_contract_errors_are_separated_from_expectation_errors() {
        let case = r4_stuck_noul_plus_state_mismatch_case();
        let outcome = evaluate_case(&case);
        assert_eq!(
            outcome.contract_errors.len(),
            1,
            "exactly the missing stuck.noul is a contract error: {:?}",
            outcome.contract_errors
        );
        assert!(
            outcome.contract_errors[0].contains("answers.stuck.noul"),
            "the contract error must name stuck.noul, got {:?}",
            outcome.contract_errors
        );
        assert_eq!(
            outcome.errors.len(),
            2,
            "full diagnostics keep the contract error plus the state mismatch: {:?}",
            outcome.errors
        );
        assert!(
            outcome
                .errors
                .iter()
                .any(|error| error.contains("state mismatch")),
            "expected a state mismatch in errors, got {:?}",
            outcome.errors
        );
        assert_eq!(outcome.status, CaseStatus::Failed);
        // The state drift is measured by accuracy and is not a structural count.
        assert_eq!(outcome.structural_failures, 0);

        let report = evaluate_dataset(&GoldenDataset {
            version: 1,
            cases: vec![case.clone()],
        });
        assert_eq!(
            report.contract.failures.len(),
            1,
            "only the wire defect reaches contract.failures: {:?}",
            report.contract.failures
        );
        assert!(
            report.contract.failures[0].contains("r4_p2_5_stuck_noul_plus_state_mismatch"),
            "contract failure is prefixed with the case id: {:?}",
            report.contract.failures
        );

        let lenient_contract_budget = EvalThresholds {
            min_accuracy: 0.0,
            min_precision: 0.0,
            min_recall: 0.0,
            min_f1: 0.0,
            max_contract_failures: 1,
        };
        assert!(
            report.meets_thresholds(&lenient_contract_budget),
            "one contract failure plus a state mismatch must fit a contract budget of 1 \
             (structural_failures={}, contract={:?})",
            report.structural_failures,
            report.contract.failures
        );

        let strict_contract_budget = EvalThresholds {
            max_contract_failures: 0,
            ..lenient_contract_budget
        };
        assert!(
            !report.meets_thresholds(&strict_contract_budget),
            "the real stuck.noul contract failure must still fail a zero budget"
        );
    }

    /// R11 P2-4 (runner side, negative): a `CaseTier::Jev` case built
    /// directly (bypassing `GoldenDataset::from_json_str` validation) with
    /// `expected.ambiguity: None` is evaluated against an `Ambiguous` rules
    /// verdict (`QuietLive`). The unconditional ambiguity comparison must
    /// add exactly one structural failure, record an
    /// `ambiguity mismatch: expected None, got Some(QuietLive)` diagnostic,
    /// and fail the case — before R11 the `if let Some(exp_amb)` guard
    /// skipped the comparison when the expectation was omitted.
    #[test]
    fn r11_p2_4_jev_none_ambiguity_expectation_against_ambiguous_fails() {
        let dataset = load_golden();
        let green = case_by_id(&dataset, "tier2_quiet_live_thinking_working");
        let (ambiguity, _guess) = ambiguous_parts(green);
        assert_eq!(ambiguity, Ambiguity::QuietLive);
        assert_eq!(green.expected.ambiguity, Some(Ambiguity::QuietLive));

        let mut omitted = green.clone();
        omitted.id = "r11_p2_4_jev_omitted_ambiguity".into();
        omitted.expected.ambiguity = None;

        let outcome = evaluate_case(&omitted);
        assert_eq!(
            outcome.observed_ambiguity,
            Some(Ambiguity::QuietLive),
            "the Jev-Ambiguous arm must observe the real rules ambiguity"
        );
        assert_eq!(
            outcome.structural_failures, 1,
            "the omitted ambiguity expectation is the only new structural mismatch: {:?}",
            outcome.errors
        );
        assert!(
            outcome
                .errors
                .iter()
                .any(|error| error.contains("ambiguity mismatch: expected None")
                    && error.contains("Some(QuietLive)")),
            "expected an unconditional None-vs-Some ambiguity diagnostic, got {:?}",
            outcome.errors
        );
        assert_eq!(outcome.status, CaseStatus::Failed);
        // The wire contract for the curated reply is still clean; the failure
        // is purely the expectation comparison.
        assert!(
            outcome.contract_ok,
            "curated reply stays contract-valid: {:?}",
            outcome.contract_errors
        );
        assert!(outcome.contract_errors.is_empty());
    }

    /// R11 P2-4 (runner side, positive + wrong-Some control): the same
    /// Tier-2 fixture with the matching `Some(QuietLive)` expectation passes
    /// with zero errors and zero structural failures; pinning a DIFFERENT
    /// `Some(ambiguity)` (`Lost`) is an unconditional mismatch that fails the
    /// case with one structural failure. This mirrors the dataset validator's
    /// tier shape invariant through `evaluate_case` directly.
    #[test]
    fn r11_p2_4_jev_matching_some_ambiguity_passes_wrong_some_fails() {
        let dataset = load_golden();
        let green = case_by_id(&dataset, "tier2_quiet_live_thinking_working");

        // Positive control: the unmodified curated case is fully green.
        let matched = evaluate_case(green);
        assert!(
            matched.errors.is_empty(),
            "matching Some(QuietLive) expectation must pass: {:?}",
            matched.errors
        );
        assert_eq!(matched.status, CaseStatus::Passed);
        assert_eq!(matched.structural_failures, 0);
        assert_eq!(matched.expected_ambiguity, Some(Ambiguity::QuietLive));
        assert_eq!(matched.observed_ambiguity, Some(Ambiguity::QuietLive));

        // Wrong concrete ambiguity kind must be caught unconditionally.
        let mut wrong = green.clone();
        wrong.id = "r11_p2_4_jev_wrong_ambiguity".into();
        wrong.expected.ambiguity = Some(Ambiguity::Lost);
        let outcome = evaluate_case(&wrong);
        assert_eq!(outcome.observed_ambiguity, Some(Ambiguity::QuietLive));
        assert_eq!(outcome.structural_failures, 1);
        assert!(
            outcome
                .errors
                .iter()
                .any(|error| error.contains("ambiguity mismatch")
                    && error.contains("expected Some(Lost)")
                    && error.contains("got Some(QuietLive)")),
            "expected a Some(Lost)-vs-Some(QuietLive) mismatch, got {:?}",
            outcome.errors
        );
        assert_eq!(outcome.status, CaseStatus::Failed);

        // Tier-1 Rules semantics: a directly constructed Rules case with
        // `ambiguity: None` on the Certain arm observes `None` and the
        // unconditional comparison is `None == None` (no ambiguity failure).
        let rules_case = GoldenCase {
            id: "r11_p2_4_rules_none_ambiguity".into(),
            description: "Rules tier with no ambiguity expectation".into(),
            tier: CaseTier::Rules,
            input: JudgeInput {
                phase: ExecutionPhase::Running,
                open_tools: 1,
                permission_pending: true,
                ..JudgeInput::default()
            },
            jev_reply: None,
            human_reply: None,
            expected: ExpectedVerdict {
                state: SemanticState::Blocked,
                ambiguity: None,
                wait_reason: Some(WaitReason::WaitingForUserPermission),
                needs_you: true,
                attention_reason: Some("permission".into()),
            },
        };
        let rules_outcome = evaluate_case(&rules_case);
        assert_eq!(rules_outcome.observed_ambiguity, None);
        assert!(
            !rules_outcome
                .errors
                .iter()
                .any(|error| error.contains("ambiguity mismatch")),
            "Rules Certain arm with None expectation must not mismatch: {:?}",
            rules_outcome.errors
        );
        assert_eq!(rules_outcome.status, CaseStatus::Passed);
    }
}
