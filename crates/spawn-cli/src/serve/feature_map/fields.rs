//! One capability's fields as a mapping writes them: ids, tags, files,
//! relations, and the typed field readers.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use super::model::Relation;

/// Allowed values for a relation's `kind` field.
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

pub(super) fn validate_feature_id(id: &str, place: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 80
        || !id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
    {
        return Err(format!(
            "{place} is lowercase letters, digits, - and _ (at most 80), not `{id}`"
        ));
    }
    Ok(())
}

pub(super) fn tags_of(object: &Map<String, Value>, at: &str) -> Result<Vec<String>, String> {
    let Some(value) = object.get("tags") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let list = value
        .as_array()
        .ok_or_else(|| format!("{at}.tags is an array"))?;
    if list.len() > 50 {
        return Err(format!("{at}.tags has at most 50 entries"));
    }
    let mut out = Vec::with_capacity(list.len());
    let mut seen = BTreeSet::new();
    for (index, entry) in list.iter().enumerate() {
        let place = format!("{at}.tags[{index}]");
        let raw = entry
            .as_str()
            .ok_or_else(|| format!("{place} is a string, not {entry}"))?;
        let tag = raw.trim();
        if tag.is_empty()
            || tag.len() > 40
            || !tag.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
            })
        {
            return Err(format!(
                "{place} is a lowercase tag (letters, digits, - and _, at most 40), not `{raw}`"
            ));
        }
        if seen.insert(tag.to_string()) {
            out.push(tag.to_string());
        }
    }
    Ok(out)
}

pub(super) fn files_of(object: &Map<String, Value>, at: &str) -> Result<Vec<String>, String> {
    let Some(value) = object.get("files") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let list = value
        .as_array()
        .ok_or_else(|| format!("{at}.files is an array"))?;
    if list.len() > 500 {
        return Err(format!("{at}.files has at most 500 entries"));
    }
    let mut out = Vec::with_capacity(list.len());
    let mut seen = BTreeSet::new();
    for (index, entry) in list.iter().enumerate() {
        let place = format!("{at}.files[{index}]");
        let raw = entry
            .as_str()
            .ok_or_else(|| format!("{place} is a string, not {entry}"))?;
        let normalized = normalize_repo_path(raw, &place)?;
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    Ok(out)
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
    let mut parts: Vec<&str> = Vec::new();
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
    let Some(value) = object.get("relations") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let list = value
        .as_array()
        .ok_or_else(|| format!("{at}.relations is an array"))?;
    if list.len() > 200 {
        return Err(format!("{at}.relations has at most 200 entries"));
    }
    let mut out: Vec<Relation> = Vec::with_capacity(list.len());
    for (index, entry) in list.iter().enumerate() {
        let place = format!("{at}.relations[{index}]");
        let obj = entry
            .as_object()
            .ok_or_else(|| format!("{place} is an object"))?;
        if let Some(key) = obj
            .keys()
            .find(|key| !matches!(key.as_str(), "kind" | "target" | "label" | "note"))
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
        let label = optional_text(obj, "label", &place)?
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        if let Some(label_text) = &label
            && (label_text.chars().count() > 120 || label_text.chars().any(char::is_control))
        {
            return Err(format!(
                "{place}.label is at most 120 characters without control characters"
            ));
        }
        let note = optional_text(obj, "note", &place)?
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        if let Some(note_text) = &note
            && (note_text.chars().count() > 500 || note_text.chars().any(char::is_control))
        {
            return Err(format!(
                "{place}.note is at most 500 characters without control characters"
            ));
        }
        let label = label.or(note);
        if let Some(existing) = out
            .iter_mut()
            .find(|existing| existing.kind == kind && existing.target == target)
        {
            if existing.label.is_none() {
                existing.label = label;
            }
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
        .filter(|number| *number >= 1)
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
            .filter(|number| *number >= 1)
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
