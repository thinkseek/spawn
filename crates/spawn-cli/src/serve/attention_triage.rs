//! `POST /api/attention/triage`: the owner settles, snoozes or wakes Home's
//! attention items (#620), a batch at a time.
//!
//! ```text
//! {"set": [{"target": "<action_required item key>",
//!           "to": {"kind": "active"} | {"kind": "settled"}
//!               | {"kind": "snoozed", "for_ms": 3600000}}]}
//! -> 200 {"now_ms": 1793957840898, "undo": [<the same shape>]}
//! ```
//!
//! The batch is applied in one transaction by the human login
//! (`spawn_human_attention_triage`); `undo` is the batch that puts every
//! target back, posted as is to undo. A snooze is a length on the server's
//! clock, never a client's time. What an item's bucket is then is
//! `/api/home`'s to say (`home::actions::bucket`): a newer event wakes it.

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::json;
use spawn_core::port::StoreError;
use spawn_postgres::{MAX_SNOOZE_MS, MAX_TRIAGE_TARGET_BYTES, TriageSet, TriageTo};
use tiny_http::{Method, Request};

use super::{
    AuthPrincipal, BAD_REQUEST, Shared, checkout_human, json_response, not_allowed, write_body,
};

/// Most items in one batch (a drag over a long list included).
pub(super) const MAX_TRIAGE_BATCH: usize = 200;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TriageBody {
    set: Vec<TriageSet>,
}

/// The checked batch of `body`: 1 to [`MAX_TRIAGE_BATCH`] distinct, non-empty
/// targets, each snooze 1 ms to 30 days; else 400 and why.
pub(super) fn parse(body: &[u8]) -> Result<Vec<TriageSet>, (u16, String)> {
    let bad = |why: String| (400, format!("{BAD_REQUEST}{why}"));
    let TriageBody { set } =
        serde_json::from_slice(body).map_err(|error| bad(format!("a triage: {error}")))?;
    if set.is_empty() || set.len() > MAX_TRIAGE_BATCH {
        return Err(bad(format!(
            "a triage sets 1 to {MAX_TRIAGE_BATCH} items, not {}",
            set.len()
        )));
    }
    let mut seen = BTreeSet::new();
    for entry in &set {
        if entry.target.is_empty() || entry.target.len() > MAX_TRIAGE_TARGET_BYTES {
            return Err(bad(format!(
                "a target is 1 to {MAX_TRIAGE_TARGET_BYTES} bytes"
            )));
        }
        if !seen.insert(entry.target.as_str()) {
            return Err(bad(format!("{:?} is set twice", entry.target)));
        }
        if let TriageTo::Snoozed { for_ms } = entry.to
            && !(1..=MAX_SNOOZE_MS).contains(&for_ms)
        {
            return Err(bad(format!(
                "a snooze lasts 1 to {MAX_SNOOZE_MS} ms, not {for_ms}"
            )));
        }
    }
    Ok(set)
}

fn triaged(
    request: &mut Request,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<serde_json::Value, (u16, String)> {
    let (body, _) = write_body(request, access, shared, "a triage")?;
    let set = parse(&body)?;
    let conn = checkout_human(shared)?;
    let applied = conn.human_attention_triage(&set).map_err(|error| {
        if matches!(error, StoreError::Backend(_) | StoreError::Unreachable(_)) {
            conn.mark_broken();
        }
        (500, error.to_string())
    })?;
    // The next read of Home sees this write, not a kept answer from before.
    super::home::forget();
    Ok(json!(applied))
}

/// Answer `POST /api/attention/triage`.
pub(super) fn respond(
    mut request: Request,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let (status, body) = match triaged(&mut request, access, shared) {
        Ok(answer) => (200, answer),
        Err((status, error)) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(body: &str) -> String {
        parse(body.as_bytes()).expect_err(body).1
    }

    #[test]
    fn a_batch_parses_each_kind_and_refuses_anything_else() {
        let set = parse(
            br#"{"set": [{"target": "a", "to": {"kind": "settled"}},
                         {"target": "b", "to": {"kind": "snoozed", "for_ms": 3600000}},
                         {"target": "c", "to": {"kind": "active"}}]}"#,
        )
        .expect("parses");
        assert_eq!(
            set.iter().map(|entry| entry.to).collect::<Vec<_>>(),
            vec![
                TriageTo::Settled {},
                TriageTo::Snoozed { for_ms: 3_600_000 },
                TriageTo::Active {}
            ]
        );
        // Adversarial shapes: unknown kinds and fields, a client's clock, a
        // snooze without a length, the wrong types, empty and repeated targets.
        for body in [
            r#"{"set": [{"target": "a", "to": {"kind": "pinned"}}]}"#,
            r#"{"set": [{"target": "a", "to": {"kind": "settled", "at_ms": 1}}]}"#,
            r#"{"set": [{"target": "a", "to": {"kind": "snoozed", "until_ms": 1}}]}"#,
            r#"{"set": [{"target": "a", "to": {"kind": "snoozed"}}]}"#,
            r#"{"set": [{"target": "a", "to": {"kind": "snoozed", "for_ms": "1"}}]}"#,
            r#"{"set": [{"target": "a", "to": "settled"}]}"#,
            r#"{"set": [{"target": "a", "to": {"kind": "settled"}, "by": "x"}]}"#,
            r#"{"set": [], "extra": 1}"#,
            r#"{"targets": ["a"]}"#,
        ] {
            assert!(refused(body).contains("a triage:"), "{body}");
        }
        assert!(refused(r#"{"set": []}"#).contains("1 to 200"));
        assert!(
            refused(r#"{"set": [{"target": "", "to": {"kind": "settled"}}]}"#).contains("bytes")
        );
        assert!(
            refused(
                r#"{"set": [{"target": "a", "to": {"kind": "settled"}},
                            {"target": "a", "to": {"kind": "active"}}]}"#
            )
            .contains("set twice")
        );
        for for_ms in [0, -1, MAX_SNOOZE_MS + 1] {
            let body = format!(
                r#"{{"set": [{{"target": "a", "to": {{"kind": "snoozed", "for_ms": {for_ms}}}}}]}}"#
            );
            assert!(refused(&body).contains("a snooze lasts"), "{body}");
        }
        let long = "x".repeat(MAX_TRIAGE_TARGET_BYTES + 1);
        assert!(
            refused(&format!(
                r#"{{"set": [{{"target": "{long}", "to": {{"kind": "settled"}}}}]}}"#
            ))
            .contains("bytes")
        );
    }

    #[test]
    fn a_batch_over_the_bound_is_refused() {
        let entries: Vec<String> = (0..=MAX_TRIAGE_BATCH)
            .map(|n| format!(r#"{{"target": "t{n}", "to": {{"kind": "settled"}}}}"#))
            .collect();
        let body = format!(r#"{{"set": [{}]}}"#, entries.join(","));
        assert!(refused(&body).contains("not 201"));
    }
}
