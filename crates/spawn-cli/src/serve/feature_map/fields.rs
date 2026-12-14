//! Capability field readers and validators (ids, tags, files, relations).

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use super::model::Relation;

const RELATION_KINDS: &[&str] = &[
    "depends_on",
    "blocks",
    "implements",
    "extends",
    "relates_to",
    "supersedes",
    "verifies",
    "documented_by",
    "contains",
];

fn is_slug(text: &str, max_len: usize) -> bool {
    !text.is_empty()
        && text.len() <= max_len
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn optional_array<'a>(
    object: &'a Map<String, Value>,
    field: &str,
    at: &str,
    max: usize,
) -> Result<&'a [Value], String> {
    let Some(value) = object.get(field).filter(|v| !v.is_null()) else {
        return Ok(&[]);
    };
    let list = value
        .as_array()
        .ok_or_else(|| format!("{at}.{field} is an array"))?;
    if list.len() > max {
        return Err(format!("{at}.{field} has at most {max} entries"));
    }
    Ok(list)
}

fn checked_optional_text(
    object: &Map<String, Value>,
    field: &str,
    place: &str,
    max_chars: usize,
) -> Result<Option<String>, String> {
    let value = optional_text(object, field, place)?
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    if let Some(text) = &value
        && (text.chars().count() > max_chars || text.chars().any(char::is_control))
    {
        return Err(format!(
            "{place}.{field} is at most {max_chars} characters without control characters"
        ));
    }
    Ok(value)
}

pub(super) fn validate_feature_id(id: &str, place: &str) -> Result<(), String> {
    if !is_slug(id, 80) {
        return Err(format!(
            "{place} is lowercase letters, digits, - and _ (at most 80), not `{id}`"
        ));
    }
    Ok(())
}

fn collect_unique_strings(
    object: &Map<String, Value>,
    field: &str,
    at: &str,
    max: usize,
    mut parse: impl FnMut(&str, &str) -> Result<String, String>,
) -> Result<Vec<String>, String> {
    let list = optional_array(object, field, at, max)?;
    let mut out = Vec::with_capacity(list.len());
    let mut seen = BTreeSet::new();
    for (index, entry) in list.iter().enumerate() {
        let place = format!("{at}.{field}[{index}]");
        let raw = entry
            .as_str()
            .ok_or_else(|| format!("{place} is a string, not {entry}"))?;
        let val = parse(raw, &place)?;
        if seen.insert(val.clone()) {
            out.push(val);
        }
    }
    Ok(out)
}

pub(super) fn tags_of(object: &Map<String, Value>, at: &str) -> Result<Vec<String>, String> {
    collect_unique_strings(object, "tags", at, 50, |raw, place| {
        let tag = raw.trim();
        is_slug(tag, 40).then(|| tag.to_string()).ok_or_else(|| {
            format!(
                "{place} is a lowercase tag (letters, digits, - and _, at most 40), not `{raw}`"
            )
        })
    })
}

pub(super) fn files_of(object: &Map<String, Value>, at: &str) -> Result<Vec<String>, String> {
    collect_unique_strings(object, "files", at, 500, normalize_repo_path)
}

fn normalize_repo_path(raw: &str, place: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > 400 {
        return Err(format!(
            "{place} is a non-empty repo-relative path (at most 400 bytes)"
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err(format!("{place} must not contain control characters"));
    }
    if raw.starts_with('/') {
        return Err(format!(
            "{place} must be repo-relative without a leading `/`, not `{raw}`"
        ));
    }
    if raw.contains('\\') {
        return Err(format!(
            "{place} must use POSIX `/` separators, not `{raw}`"
        ));
    }
    let mut parts = Vec::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(format!("{place} must not contain `..`, not `{raw}`"));
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        return Err(format!("{place} is an empty path, not `{raw}`"));
    }
    Ok(parts.join("/"))
}

pub(super) fn relations_of(object: &Map<String, Value>, at: &str) -> Result<Vec<Relation>, String> {
    let list = optional_array(object, "relations", at, 200)?;
    let mut out: Vec<Relation> = Vec::with_capacity(list.len());
    for (index, entry) in list.iter().enumerate() {
        let place = format!("{at}.relations[{index}]");
        let obj = entry
            .as_object()
            .ok_or_else(|| format!("{place} is an object"))?;
        if let Some(key) = obj
            .keys()
            .find(|k| !matches!(k.as_str(), "kind" | "target" | "label" | "note"))
        {
            return Err(format!("{place} has an unknown field `{key}`"));
        }
        let kind = required_text(obj, "kind", &place)?;
        if !RELATION_KINDS.contains(&kind.as_str()) {
            return Err(format!(
                "{place}.kind must be one of {}, not `{kind}`",
                RELATION_KINDS.join(", ")
            ));
        }
        let target = required_text(obj, "target", &place)?;
        validate_feature_id(&target, &format!("{place}.target"))?;
        let label = checked_optional_text(obj, "label", &place, 120)?
            .or(checked_optional_text(obj, "note", &place, 500)?);
        if let Some(existing) = out
            .iter_mut()
            .find(|e| e.kind == kind && e.target == target)
        {
            existing.label = existing.label.take().or(label);
            continue;
        }
        out.push(Relation {
            kind,
            target,
            label,
        });
    }
    Ok(out)
}

pub(super) fn required_positive(
    object: &Map<String, Value>,
    name: &str,
    at: &str,
) -> Result<i64, String> {
    object
        .get(name)
        .and_then(Value::as_i64)
        .filter(|n| *n >= 1)
        .ok_or_else(|| format!("{at}.{name} is a whole number from 1"))
}

pub(super) fn optional_positive(
    object: &Map<String, Value>,
    name: &str,
    at: &str,
) -> Result<Option<i64>, String> {
    match object.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .filter(|n| *n >= 1)
            .map(Some)
            .ok_or_else(|| format!("{at}.{name} is a whole number from 1, not {value}")),
    }
}

pub(super) fn required_text(
    object: &Map<String, Value>,
    name: &str,
    at: &str,
) -> Result<String, String> {
    match object.get(name) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_string()),
        Some(other) => Err(format!("{at}.{name} is a non-empty string, not {other}")),
        None => Err(format!("{at} has no `{name}`")),
    }
}

pub(super) fn optional_text(
    object: &Map<String, Value>,
    name: &str,
    at: &str,
) -> Result<Option<String>, String> {
    match object.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(other) => Err(format!("{at}.{name} is a string, not {other}")),
    }
}
