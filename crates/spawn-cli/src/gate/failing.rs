//! Failing test names and load signatures read from a gate's output, for
//! the load guard's retry.

use super::names::{is_check_name, is_scenario_name};

fn push_unique_test_name(names: &mut Vec<String>, candidate: &str) {
    let name = candidate.trim();
    if !name.is_empty() && name.len() <= 160 && !names.iter().any(|seen| seen == name) {
        names.push(name.to_string());
    }
}

pub(super) fn extract_failing_tests(output: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in output.lines() {
        let mut trimmed = line.trim();
        while let Some(rest) = trimmed
            .strip_prefix("! ")
            .or_else(|| trimmed.strip_prefix("| "))
        {
            trimmed = rest.trim_start();
        }
        if let Some(rest) = trimmed.strip_prefix("test ")
            && let Some(name) = rest.strip_suffix(" ... FAILED")
        {
            push_unique_test_name(&mut names, name);
        } else if let Some(rest) = trimmed.strip_prefix("FAILED ") {
            let head = rest.split_once(": ").map_or(rest, |(name, _)| name);
            let name = head
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .trim_end_matches(':');
            push_unique_test_name(&mut names, name);
        } else if let Some(rest) = trimmed.strip_prefix("not ok ")
            && let Some((_, name)) = rest.split_once(" - ")
        {
            push_unique_test_name(&mut names, name);
        } else if let Some(name) = trimmed.strip_prefix("✖ ") {
            push_unique_test_name(&mut names, name);
        }
        if names.len() >= 8 {
            break;
        }
    }
    names
}

pub(super) fn has_load_timeout_signature(reason: &str, output: &str) -> bool {
    const MARKERS: &[&str] = &[
        "timed out",
        "timeout",
        "etimedout",
        "deadline exceeded",
        "busy bound",
        "resource temporarily unavailable",
        "cannot allocate memory",
    ];
    let lower_reason = reason.to_ascii_lowercase();
    if MARKERS.iter().any(|marker| lower_reason.contains(marker)) {
        return true;
    }
    let lower_out = output.to_ascii_lowercase();
    MARKERS.iter().any(|marker| lower_out.contains(marker))
}

pub(super) fn failing_scenario_name(reason: &str) -> String {
    for token in reason.split_whitespace() {
        let cleaned = token.trim_matches(|ch: char| {
            matches!(
                ch,
                ':' | ',' | ';' | '.' | '(' | ')' | '[' | ']' | '"' | '\''
            )
        });
        if is_check_name(cleaned) || is_scenario_name(cleaned) {
            return cleaned.to_string();
        }
    }
    if reason.contains("check-tests") {
        "check-tests.sh".to_string()
    } else {
        "gate".to_string()
    }
}
