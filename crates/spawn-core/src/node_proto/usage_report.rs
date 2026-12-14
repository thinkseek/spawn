//! The usage-source report a node emits beside its six-field `model_usage`

use serde_json::{Map, Value};

/// The `agent.observed` event kind that carries one execution attempt's
pub const USAGE_REPORT: &str = "usage_report";

/// Where native usage came from.
pub const SOURCE_NATIVE_SESSION: &str = "native_session";
/// No native usage was read; `reason` says why.
pub const SOURCE_UNAVAILABLE: &str = "unavailable";

/// The closed missing-usage reasons (with [`SOURCE_UNAVAILABLE`]).
pub const REASONS: [&str; 5] = [
    "no_native_usage",
    "transcript_unreadable",
    "transcript_empty",
    "not_delivered",
    "no_engine",
];

/// The closed fault categories: ordinary throttling, explicit exhaustion,
pub const FAULTS: [&str; 4] = [
    "rate_limited",
    "quota_exhausted",
    "auth_failure",
    "unknown_exit",
];

/// The longest model name a report keeps (a key-sized value).
pub const MAX_REPORT_TEXT: usize = 256;

/// The report a node sent, reduced to the closed, bounded members this
pub fn normalize(metadata: &Value) -> Value {
    let Some(raw) = metadata.as_object() else {
        return Value::Object(Map::new());
    };
    let mut out = Map::new();
    let source = text(raw.get("source"), 32);
    let source = source.filter(|s| s == SOURCE_NATIVE_SESSION || s == SOURCE_UNAVAILABLE);
    if let Some(source) = &source {
        out.insert("source".into(), Value::String(source.clone()));
    }
    if let Some(reason) = text(raw.get("reason"), 64).filter(|r| REASONS.contains(&r.as_str())) {
        out.insert("reason".into(), Value::String(reason));
    }
    if let Some(attempt) = integer(raw.get("attempt")) {
        out.insert("attempt".into(), attempt.into());
    }
    for name in ["requested_model", "reported_model"] {
        if let Some(value) = text(raw.get(name), MAX_REPORT_TEXT) {
            out.insert(name.into(), Value::String(value));
        }
    }
    if let Some(account) = text(raw.get("account"), 21)
        && valid_pool_digest(&account)
    {
        out.insert("account".into(), Value::String(account));
    }
    let fault = text(raw.get("fault"), 32).filter(|f| FAULTS.contains(&f.as_str()));
    if let Some(fault) = &fault {
        out.insert("fault".into(), Value::String(fault.clone()));
    }
    let sampled = integer(raw.get("sampled_at_ms")).filter(|ms| *ms > 0);
    if let Some(sampled) = sampled {
        out.insert("sampled_at_ms".into(), sampled.into());
    }
    let reset = integer(raw.get("quota_reset_at_ms")).filter(|reset| *reset > 0);
    if fault.as_deref() == Some("quota_exhausted")
        && let (Some(reset), Some(sampled)) = (reset, sampled)
        && reset > sampled
    {
        out.insert("quota_reset_at_ms".into(), reset.into());
    }
    Value::Object(out)
}

fn text(value: Option<&Value>, max: usize) -> Option<String> {
    let text = value?.as_str()?;
    (!text.is_empty() && text.len() <= max && !text.chars().any(char::is_control))
        .then(|| text.to_string())
}

fn integer(value: Option<&Value>) -> Option<u64> {
    let value = value?.as_u64()?;
    (value < (1 << 53)).then_some(value)
}

fn valid_pool_digest(account: &str) -> bool {
    let Some(hex) = account.strip_prefix("keep:") else {
        return false;
    };
    hex.len() == 16
        && hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
