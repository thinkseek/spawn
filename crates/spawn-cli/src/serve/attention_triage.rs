//! `POST /api/attention/triage`: batch settle/snooze/wake Home attention items (#620).

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::json;
use spawn_core::port::StoreError;
use spawn_postgres::{MAX_SNOOZE_MS, MAX_TRIAGE_TARGET_BYTES, TriageSet, TriageTo};
use tiny_http::Request;

use super::{AuthPrincipal, BAD_REQUEST, Shared, checkout_human, respond_post, write_body};

pub(super) const MAX_TRIAGE_BATCH: usize = 200;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TriageBody {
    set: Vec<TriageSet>,
}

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

pub(super) fn respond(
    request: Request,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    respond_post(request, |req| {
        let (body, _) = write_body(req, access, shared, "a triage")?;
        let set = parse(&body)?;
        let conn = checkout_human(shared)?;
        let applied = conn.human_attention_triage(&set).map_err(|error| {
            if matches!(error, StoreError::Backend(_) | StoreError::Unreachable(_)) {
                conn.mark_broken();
            }
            (500, error.to_string())
        })?;
        super::home::forget();
        Ok((200, json!(applied)))
    })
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
