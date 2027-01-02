//! `POST /api/alerts/resolve`: transition open ops alerts to `cleared` in `spawn_alerts`.

use std::collections::BTreeSet;

use serde::Deserialize;
use spawn_core::port::StoreError;
use tiny_http::Request;

use super::{AuthPrincipal, BAD_REQUEST, Shared, checkout_human, respond_post, write_body};

pub(super) const MAX_RESOLVE_BATCH: usize = 50;
pub(super) const MAX_KEY_BYTES: usize = 512;
pub(super) const MAX_NOTE_CHARS: usize = 500;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveBody {
    keys: Vec<String>,
    #[serde(default)]
    note: Option<String>,
}

pub(super) fn parse(body: &[u8]) -> Result<(Vec<String>, Option<String>), (u16, String)> {
    let bad = |why: String| (400, format!("{BAD_REQUEST}{why}"));
    let ResolveBody { keys, note } =
        serde_json::from_slice(body).map_err(|error| bad(format!("an alert resolve: {error}")))?;
    if keys.is_empty() || keys.len() > MAX_RESOLVE_BATCH {
        return Err(bad(format!(
            "an alert resolve names 1 to {MAX_RESOLVE_BATCH} keys, not {}",
            keys.len()
        )));
    }
    let mut seen = BTreeSet::new();
    for key in &keys {
        if key.trim().is_empty() || key.len() > MAX_KEY_BYTES {
            return Err(bad(format!("an alert key is 1 to {MAX_KEY_BYTES} bytes")));
        }
        if !seen.insert(key.as_str()) {
            return Err(bad(format!("{key:?} is listed twice")));
        }
    }
    let clean_note = note.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(ref text) = clean_note
        && text.chars().count() > MAX_NOTE_CHARS
    {
        return Err(bad(format!(
            "an alert resolve note is at most {MAX_NOTE_CHARS} characters"
        )));
    }
    Ok((keys, clean_note))
}

pub(super) fn respond(
    request: Request,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    respond_post(request, |req| {
        let (body, _) = write_body(req, access, shared, "an alert resolve")?;
        let (keys, note) = parse(&body)?;
        let conn = checkout_human(shared)?;
        let resolved = conn
            .alert_resolve(&keys, note.as_deref())
            .map_err(|error| {
                if matches!(error, StoreError::Backend(_) | StoreError::Unreachable(_)) {
                    conn.mark_broken();
                }
                (500, error.to_string())
            })?;
        super::home::forget();
        Ok((200, resolved))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(body: &str) -> String {
        parse(body.as_bytes()).expect_err(body).1
    }

    #[test]
    fn parses_valid_keys_and_refuses_adversarial_shapes() {
        let (keys, note) =
            parse(br#"{"keys": ["backup_budget:1", "drill_failed:2"], "note": "  fixed  "}"#)
                .expect("valid");
        assert_eq!(keys, vec!["backup_budget:1", "drill_failed:2"]);
        assert_eq!(note.as_deref(), Some("fixed"));

        let (keys_only, no_note) = parse(br#"{"keys": ["a"]}"#).expect("without note");
        assert_eq!(keys_only, vec!["a"]);
        assert_eq!(no_note, None);

        for body in [
            r#"{"keys": ["a"], "extra": 1}"#,
            r#"{"keys": "a"}"#,
            r#"{"keys": [123]}"#,
            r#"{"target": "a"}"#,
        ] {
            assert!(refused(body).contains("an alert resolve:"), "{body}");
        }
        assert!(refused(r#"{"keys": []}"#).contains("1 to 50"));
        assert!(refused(r#"{"keys": ["  "]}"#).contains("bytes"));
        assert!(refused(r#"{"keys": ["a", "a"]}"#).contains("listed twice"));
        let long_note = format!(r#"{{"keys": ["a"], "note": "{}"}}"#, "x".repeat(501));
        assert!(refused(&long_note).contains("500 characters"));
    }
}
