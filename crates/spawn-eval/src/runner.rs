//! Offline golden replay evaluator exercising `spawn_core::observe` and `spawn_jev`.

use std::path::Path;

use serde_json::Value;
use spawn_core::observation::{Ambiguity, Confidence, SemanticState, WaitReason};
use spawn_core::observe::{
    ExecutionPhase, JudgeInput, Judgement, RulesVerdict, TurnFact, attention_reason, narrow, rules,
};
use spawn_core::screen::ScreenState;
use spawn_jev::{build_request, parse_reply};

use crate::dataset::{CaseTier, EvalError, GoldenCase, GoldenDataset};
use crate::metrics::{
    BinaryMetrics, CaseOutcome, CaseStatus, ConfusionMatrix, ContractSummary, EvalReport,
};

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

/// Evaluate a single curated snapshot case against `rules()`, `spawn_jev`, `narrow()`,
/// and `attention_reason()`.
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
            let wait_reason = derive_wait_reason(state, &case.input);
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
                derive_wait_reason(state, &case.input),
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

fn evaluate_tier2(case: &GoldenCase, ambiguity: Ambiguity, guess: SemanticState) -> Tier2Eval {
    let mut errors = Vec::new();
    let mut request_input = case.input.clone();
    request_input.ambiguity = Some(ambiguity);

    let request_json = build_request(&request_input);
    let mut contract_ok =
        validate_jev_request(&request_json, &request_input, ambiguity, &mut errors);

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

    let judgement = if case.input.perpetual && ambiguity.allowed().contains(&SemanticState::Waiting)
    {
        fold_completed(&raw)
    } else {
        raw
    };
    let (narrowed_state, confidence) = narrow(ambiguity, guess, &judgement);
    let final_state = if case.input.perpetual
        && ambiguity != Ambiguity::ExitedOnItsOwn
        && narrowed_state == SemanticState::Completed
    {
        SemanticState::Waiting
    } else {
        narrowed_state
    };

    let failing_exit = ambiguity == Ambiguity::ExitedOnItsOwn && exited_failing(&case.input);
    let mut attn_reason = attention_reason(Some(ambiguity), final_state, confidence, &judgement)
        .or(failing_exit.then_some("failing_exit"))
        .map(str::to_string);
    if case
        .human_reply
        .as_deref()
        .is_some_and(has_trailing_human_question)
    {
        attn_reason = Some("human_question".to_string());
    }

    Tier2Eval {
        state: final_state,
        wait_reason: derive_wait_reason(final_state, &case.input),
        needs_you: attn_reason.is_some(),
        attention_reason: attn_reason,
        contract_ok,
        errors,
    }
}

fn validate_jev_request(
    request_json: &str,
    expected_input: &JudgeInput,
    expected_ambiguity: Ambiguity,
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

    if parsed.get("model").and_then(Value::as_str) != Some("jev-latest") {
        errors.push("build_request missing default model 'jev-latest'".to_string());
        ok = false;
    }

    let Some(state_val) = parsed.get("state") else {
        errors.push("build_request missing 'state' field".to_string());
        return false;
    };
    match serde_json::from_value::<JudgeInput>(state_val.clone()) {
        Ok(decoded) => {
            if decoded.ambiguity != Some(expected_ambiguity) {
                errors.push(format!(
                    "serialized JudgeInput ambiguity {:?} != {:?}",
                    decoded.ambiguity, expected_ambiguity
                ));
                ok = false;
            }
            if decoded.phase != expected_input.phase {
                errors.push(format!(
                    "serialized JudgeInput phase {:?} != {:?}",
                    decoded.phase, expected_input.phase
                ));
                ok = false;
            }
        }
        Err(err) => {
            errors.push(format!("serialized state failed JudgeInput decode: {err}"));
            ok = false;
        }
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

    if !criteria_preserves_wire_order(request_json) {
        errors.push(
            "questions.semantic_state.criteria does not preserve SemanticState::ALL wire order"
                .to_string(),
        );
        ok = false;
    }

    let _ = Confidence::ZERO;
    ok
}

fn criteria_preserves_wire_order(request_json: &str) -> bool {
    let Some(criteria_start) = request_json.find("\"criteria\":{") else {
        return false;
    };
    let slice = &request_json[criteria_start..];
    let mut cursor = 0;
    for state in SemanticState::ALL {
        let needle = format!("\"{}\":", state.key());
        let Some(pos) = slice[cursor..].find(&needle) else {
            return false;
        };
        cursor += pos + needle.len();
    }
    true
}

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
    if let Some(exp_wait) = case.expected.wait_reason
        && observed_wait_reason != Some(exp_wait)
    {
        errors.push(format!(
            "wait_reason mismatch: expected {exp_wait:?}, got {observed_wait_reason:?}"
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

fn fold_completed(judgement: &Judgement) -> Judgement {
    let mut folded = *judgement;
    if let Some(probabilities) = &mut folded.probabilities {
        let waiting_idx = 1;
        let completed_idx = 3;
        probabilities[waiting_idx] += probabilities[completed_idx];
        probabilities[completed_idx] = 0.0;
    }
    if folded.state == SemanticState::Completed {
        folded.state = SemanticState::Waiting;
    }
    folded
}

fn exited_failing(input: &JudgeInput) -> bool {
    matches!(
        input.phase,
        ExecutionPhase::Ended {
            exit_code: Some(code),
            ..
        } if code != 0
    )
}

fn has_trailing_human_question(reply: &str) -> bool {
    reply
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|last| last.trim_start().starts_with("HUMAN:"))
}

fn derive_wait_reason(state: SemanticState, input: &JudgeInput) -> Option<WaitReason> {
    let at_prompt =
        input.turn == Some(TurnFact::Stopped) || input.screen == Some(ScreenState::Ready);
    let waits_on_own_job = input.phase == ExecutionPhase::Running
        && !input.permission_pending
        && input.open_tools == 0
        && input.open_jobs > 0
        && input.turn != Some(TurnFact::Failed)
        && !matches!(
            input.screen,
            Some(ScreenState::Busy | ScreenState::Error | ScreenState::Permission)
        )
        && at_prompt;
    match state {
        SemanticState::Blocked if input.permission_pending => {
            Some(WaitReason::WaitingForUserPermission)
        }
        SemanticState::Waiting => {
            let truly_waiting = !input.phase.is_live()
                || (!input.permission_pending
                    && input.open_tools == 0
                    && input.screen != Some(ScreenState::Busy)
                    && at_prompt);
            truly_waiting.then_some(WaitReason::WaitingForUserInput)
        }
        SemanticState::Working if waits_on_own_job => Some(WaitReason::WaitingForBackgroundJob),
        _ => None,
    }
}
