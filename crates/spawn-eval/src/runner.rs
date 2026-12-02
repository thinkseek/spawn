//! Offline golden replay evaluator exercising `spawn_core::observe` and `spawn_jev`.
//!
//! The Tier-2 resolution (perpetual folding, narrowing, wait-reason
//! derivation, attention and trailing-`HUMAN:` override) is not duplicated
//! here: every captured reply is resolved by
//! [`spawn_core::observe::resolve_model_verdict`], the same pure helper the
//! live [`spawn_core::observe::Observer`] uses.

use std::path::Path;

use serde_json::{Map, Value};
use spawn_core::observation::{Ambiguity, SemanticState, WaitReason};
use spawn_core::observe::{
    ExecutionPhase, JudgeInput, RulesVerdict, resolve_model_verdict, rules, wait_reason,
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

    for case in &dataset.cases {
        let outcome = evaluate_case(case);
        confusion.record(outcome.expected_state, outcome.predicted_state);
        needs_you.record(outcome.expected_needs_you, outcome.predicted_needs_you);
        if case.tier == CaseTier::Jev {
            contract.total += 1;
            if outcome.contract_ok {
                contract.passed += 1;
            } else {
                for err in &outcome.errors {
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
        outcomes,
    }
}

/// Evaluate a single curated snapshot case against `rules()`, `spawn_jev`,
/// and the shared [`resolve_model_verdict`] resolution.
pub fn evaluate_case(case: &GoldenCase) -> CaseOutcome {
    let mut errors = Vec::new();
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
            let needs_you = state == SemanticState::Blocked;
            let attn_reason = if needs_you {
                Some(
                    if matches!(case.input.phase, ExecutionPhase::EndStalled(_)) {
                        "end_stalled"
                    } else {
                        "permission"
                    }
                    .to_string(),
                )
            } else {
                None
            };
            // The deterministic tier uses the production wait-reason helper
            // directly; the eval keeps no copy of that derivation.
            let wait_reason = wait_reason(state, &case.input);
            (state, None, wait_reason, needs_you, attn_reason, true)
        }
        (CaseTier::Rules, RulesVerdict::Ambiguous { ambiguity, guess }) => {
            errors.push(format!(
                "expected RulesVerdict::Certain, got Ambiguous({ambiguity:?}, guess={guess:?})"
            ));
            (guess, Some(ambiguity), None, true, None, true)
        }
        (CaseTier::Jev, RulesVerdict::Certain { state }) => {
            errors.push(format!(
                "expected RulesVerdict::Ambiguous for Tier-2 replay, got Certain({state:?})"
            ));
            (
                state,
                None,
                wait_reason(state, &case.input),
                state == SemanticState::Blocked,
                None,
                false,
            )
        }
        (CaseTier::Jev, RulesVerdict::Ambiguous { ambiguity, guess }) => {
            let tier2 = evaluate_tier2(case, ambiguity, guess);
            errors.extend(tier2.errors);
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

    check_expectations(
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
            // shape) must still carry at least one usable state weight.
            let usable_distribution = state_answer
                .get("probabilities")
                .and_then(Value::as_object)
                .is_some_and(|map| {
                    map.iter().any(|(key, value)| {
                        SemanticState::from_key(key).is_some()
                            && value.as_f64().is_some_and(f64::is_finite)
                    })
                });
            if !usable_distribution {
                errors.push(
                    "answers.semantic_state must supply a known 'choice' or a non-empty \
                     'probabilities' map with a finite weight"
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

/// Validate the request body produced by `spawn_jev::build_request`.
///
/// Checks, all against the parsed JSON (never a substring scan):
/// - `model` is a non-empty trimmed string; the evaluator does not pin the
///   model name (model selection stays in `spawn-jev`);
/// - the entire embedded `state` object equals the exact serialized
///   [`JudgeInput`] the request was built from (phase wire fields,
///   ambiguity, task, screen tail, perpetual, exit status, ...);
/// - the three question `type` markers are the wire contract;
/// - the exact path `questions.semantic_state.criteria` is an object whose
///   ordered keys are exactly [`SemanticState::ALL`] in wire order.
fn validate_jev_request(
    request_json: &str,
    expected_input: &JudgeInput,
    errors: &mut Vec<String>,
) -> bool {
    let mut ok = true;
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

    // Navigate to the exact criteria object and validate its ordered keys
    // inside that object. The crate enables serde_json `preserve_order`, so
    // parsed object iteration retains the wire insertion order.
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
    let expected_keys: Vec<&str> = SemanticState::ALL.iter().map(|state| state.key()).collect();
    let actual_keys: Vec<&str> = criteria_map.keys().map(String::as_str).collect();
    if actual_keys != expected_keys {
        errors.push(format!(
            "questions.semantic_state.criteria ordered keys mismatch: expected \
             {expected_keys:?}, got {actual_keys:?}"
        ));
        ok = false;
    }
    for (key, value) in criteria_map {
        if !value.is_string() {
            errors.push(format!(
                "questions.semantic_state.criteria.{key} must be a string"
            ));
            ok = false;
        }
    }

    ok
}

/// Compare every expected verdict field against the observed one. The
/// `wait_reason` comparison is unconditional [`Option`] equality: an omitted
/// expectation (`None`) must assert that no wait reason was observed.
fn check_expectations(
    case: &GoldenCase,
    predicted_state: SemanticState,
    observed_ambiguity: Option<Ambiguity>,
    observed_wait_reason: Option<WaitReason>,
    predicted_needs_you: bool,
    observed_attention_reason: Option<&str>,
    errors: &mut Vec<String>,
) {
    if predicted_state != case.expected.state {
        errors.push(format!(
            "state mismatch: expected {:?}, got {:?}",
            case.expected.state, predicted_state
        ));
    }
    if let Some(exp_amb) = case.expected.ambiguity
        && observed_ambiguity != Some(exp_amb)
    {
        errors.push(format!(
            "ambiguity mismatch: expected {exp_amb:?}, got {observed_ambiguity:?}"
        ));
    }
    if case.expected.wait_reason != observed_wait_reason {
        errors.push(format!(
            "wait_reason mismatch: expected {:?}, got {:?}",
            case.expected.wait_reason, observed_wait_reason
        ));
    }
    if predicted_needs_you != case.expected.needs_you {
        errors.push(format!(
            "needs_you mismatch: expected {}, got {}",
            case.expected.needs_you, predicted_needs_you
        ));
    }
    if let Some(exp_attn) = case.expected.attention_reason.as_deref()
        && observed_attention_reason != Some(exp_attn)
    {
        errors.push(format!(
            "attention_reason mismatch: expected {exp_attn:?}, got {observed_attention_reason:?}"
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::Value;
    use spawn_core::observation::{Ambiguity, SemanticState, WaitReason};
    use spawn_core::observe::{
        ExecutionPhase, JudgeInput, RulesVerdict, resolve_model_verdict, rules,
    };
    use spawn_core::screen::ScreenState;
    use spawn_jev::parse_reply;

    use crate::dataset::{CaseTier, ExpectedVerdict, GoldenCase, GoldenDataset};
    use crate::metrics::CaseStatus;

    use super::{evaluate_case, validate_golden_jev_reply, validate_jev_request};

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

    /// P1-1: the request validator accepts any non-empty trimmed model name
    /// (including a custom model and padded `jev-latest`) and rejects empty
    /// or whitespace-only model strings; it no longer hardcodes `jev-latest`.
    #[test]
    fn p1_1_model_is_only_required_to_be_nonempty_trimmed() {
        let input = ambiguous_input();
        let request_json = spawn_jev::build_request(&input);
        let mut errors = Vec::new();
        assert!(
            validate_jev_request(&request_json, &input, &mut errors),
            "canonical request must validate: {errors:?}"
        );

        for model in ["custom-model-9", "gpt-4o", "  jev-latest  "] {
            let mutated = request_json.replace(
                "\"model\":\"jev-latest\"",
                &format!("\"model\":\"{model}\""),
            );
            assert_ne!(
                mutated, request_json,
                "test mutation must hit the model field"
            );
            let mut errors = Vec::new();
            assert!(
                validate_jev_request(&mutated, &input, &mut errors),
                "model {model:?} must be accepted: {errors:?}"
            );
        }

        for bad in ["", "   ", "\t\n"] {
            // Mutate through a parsed Value so control characters are escaped
            // properly instead of corrupting the JSON text.
            let mut value: Value = serde_json::from_str(&request_json).unwrap();
            value["model"] = Value::String(bad.to_string());
            let mutated = serde_json::to_string(&value).unwrap();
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

        // A one-field state mutation (task) is caught by the full-state compare.
        let mut value: Value = serde_json::from_str(&request_json).unwrap();
        value["state"]
            .as_object_mut()
            .unwrap()
            .insert("task".into(), Value::String("changed task".into()));
        let mutated = serde_json::to_string(&value).unwrap();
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
        let mut value: Value = serde_json::from_str(&request_json).unwrap();
        let criteria = value
            .pointer_mut("/questions/semantic_state/criteria")
            .expect("criteria path exists");
        let map = criteria.as_object_mut().expect("criteria is an object");
        let mut entries: Vec<(String, Value)> = map
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        assert_eq!(entries.len(), 5);
        entries.swap(0, 1);
        let mut reordered = serde_json::Map::new();
        for (key, value) in entries {
            reordered.insert(key, value);
        }
        *criteria = Value::Object(reordered);
        let mutated = serde_json::to_string(&value).unwrap();
        let mut errors = Vec::new();
        assert!(!validate_jev_request(&mutated, &input, &mut errors));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("criteria ordered keys mismatch")),
            "expected criteria order error, got {errors:?}"
        );

        // Missing criteria path.
        let mut value: Value = serde_json::from_str(&request_json).unwrap();
        value
            .pointer_mut("/questions/semantic_state")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("criteria");
        let mutated = serde_json::to_string(&value).unwrap();
        let mut errors = Vec::new();
        assert!(!validate_jev_request(&mutated, &input, &mut errors));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("criteria is missing")),
            "expected missing-criteria error, got {errors:?}"
        );

        // Criteria present but not an object.
        let mut value: Value = serde_json::from_str(&request_json).unwrap();
        *value
            .pointer_mut("/questions/semantic_state/criteria")
            .unwrap() = Value::Array(vec![]);
        let mutated = serde_json::to_string(&value).unwrap();
        let mut errors = Vec::new();
        assert!(!validate_jev_request(&mutated, &input, &mut errors));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("criteria must be a JSON object")),
            "expected criteria object error, got {errors:?}"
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
}
