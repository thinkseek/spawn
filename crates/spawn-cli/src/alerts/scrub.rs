//! URL-credential scrubbing for alert text and evidence.

use serde_json::Value;

pub(crate) fn scrub(text: &str) -> String {
    let sep = |c: char| c.is_whitespace() || matches!(c, '"' | '\'');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("://") {
        let start = rest[..index].rfind(sep).map_or(0, |at| at + 1);
        let end = rest[index..].find(sep).unwrap_or(rest.len() - index);
        out.push_str(&rest[..start]);
        out.push_str(&redact(&rest[start..index + end]));
        rest = &rest[index + end..];
    }
    out.push_str(rest);
    out
}

fn redact(token: &str) -> String {
    let Some((scheme, rest)) = token.split_once("://") else {
        return token.to_string();
    };
    let Some(at) = rest.rfind('@') else {
        return token.to_string();
    };
    let Some(colon) = rest[..at].find(':') else {
        return token.to_string();
    };
    format!("{scheme}://{}:***{}", &rest[..colon], &rest[at..])
}

pub(super) fn scrub_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(scrub(text)),
        Value::Array(items) => Value::Array(items.iter().map(scrub_value).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), scrub_value(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}
