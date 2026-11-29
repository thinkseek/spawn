//! A capability's `sources` ([`sources_of`]): identities and links, native or
//! external.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::fields::{optional_positive, optional_text, required_positive, required_text};
use super::model::{Native, Source};

/// A capability's `sources`: identities and links, native or external.
/// Two sources with one canonical reference are one source (the first
/// title and URL win, the missing one is filled); an objective may belong
/// to one capability in a mission.
pub(super) fn sources_of(
    object: &Map<String, Value>,
    at: &str,
    mission_id: i64,
    feature: &str,
    claims: &mut BTreeMap<u32, String>,
) -> Result<Vec<Source>, String> {
    let Some(value) = object.get("sources") else {
        return Ok(Vec::new());
    };
    let list = value
        .as_array()
        .ok_or_else(|| format!("{at}.sources is an array"))?;
    let mut sources: Vec<Source> = Vec::with_capacity(list.len());
    for (index, entry) in list.iter().enumerate() {
        let place = format!("{at}.sources[{index}]");
        let source = parse_source(entry, &place, mission_id)?;
        // The same objective twice in one capability is one source (it is
        // deduplicated below); two capabilities claiming it would count its
        // records twice, and that is refused.
        if let Some(Native::Objective { objective, .. }) = &source.native {
            if let Some(other) = claims.get(objective)
                && other != feature
            {
                return Err(format!(
                    "objective {objective} is in both `{other}` and `{feature}`: give it to one"
                ));
            }
            claims.insert(*objective, feature.to_string());
        }
        if let Some(seen) = sources
            .iter_mut()
            .find(|seen| seen.reference == source.reference)
        {
            if seen.url.is_none() {
                seen.url = source.url;
            }
            if seen.title.is_none() {
                seen.title = source.title;
            }
            continue;
        }
        sources.push(source);
    }
    Ok(sources)
}

/// One source: `kind` and the fields its kind takes. Native kinds name the
/// record they link (`objective`, `mission`, `task`, `verification`,
/// `deploy`); any other kind is an external reference with a stable `ref`
/// and an optional http(s) `url`. External or source content is data, never
/// authorization.
#[allow(clippy::too_many_lines)] // one field table per source kind
fn parse_source(entry: &Value, place: &str, mission_id: i64) -> Result<Source, String> {
    let object = entry
        .as_object()
        .ok_or_else(|| format!("{place} is an object with a `kind`"))?;
    let kind = required_text(object, "kind", place)?;
    if kind.len() > 40
        || !kind
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase())
        || !kind.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
    {
        return Err(format!(
            "{place}.kind is a lowercase word (letters, digits, - and _), not `{kind}`"
        ));
    }
    let title = optional_text(object, "title", place)?.filter(|title| !title.trim().is_empty());
    let refuse = |allowed: &[&str]| -> Result<(), String> {
        if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
            return Err(format!("{place} has an unknown field `{key}` for `{kind}`"));
        }
        Ok(())
    };
    match kind.as_str() {
        "objective" | "verification" => {
            refuse(&["kind", "mission", "objective", "title"])?;
            let mission = optional_positive(object, "mission", place)?.unwrap_or(mission_id);
            // 0 means the caller does not know the mission yet (`mission
            // add` validates before the mission has an id): any mission the
            // source names is then the one it will belong to.
            if mission_id > 0 && mission != mission_id {
                return Err(format!(
                    "{place} names mission {mission}, not this map's mission {mission_id}"
                ));
            }
            let objective = required_positive(object, "objective", place)?;
            let objective = u32::try_from(objective)
                .map_err(|_| format!("{place}.objective is a whole number from 1"))?;
            let native = if kind == "objective" {
                Native::Objective { mission, objective }
            } else {
                Native::Verification { mission, objective }
            };
            Ok(Source {
                reference: format!("{kind}:{mission}/{objective:03}"),
                kind,
                url: None,
                title,
                native: Some(native),
            })
        }
        "mission" => {
            refuse(&["kind", "mission", "title"])?;
            let mission = required_positive(object, "mission", place)?;
            Ok(Source {
                reference: format!("mission:{mission}"),
                kind,
                url: None,
                title,
                native: Some(Native::Mission(mission)),
            })
        }
        "task" => {
            refuse(&["kind", "task", "title"])?;
            let task = required_positive(object, "task", place)?;
            Ok(Source {
                reference: format!("task:{task}"),
                kind,
                url: None,
                title,
                native: Some(Native::Task(task)),
            })
        }
        "deploy" => {
            refuse(&["kind", "event", "title"])?;
            let event = required_positive(object, "event", place)?;
            Ok(Source {
                reference: format!("deploy:{event}"),
                kind,
                url: None,
                title,
                native: Some(Native::Deploy(event)),
            })
        }
        _ => {
            refuse(&["kind", "ref", "url", "title"])?;
            let reference = required_text(object, "ref", place)?;
            if reference.chars().count() > 300 || reference.chars().any(char::is_control) {
                return Err(format!(
                    "{place}.ref is at most 300 characters, without control characters"
                ));
            }
            let url = optional_text(object, "url", place)?.filter(|url| !url.trim().is_empty());
            if let Some(url) = &url
                && (url.len() > 2000
                    || url.chars().any(char::is_whitespace)
                    || !(url.starts_with("https://") || url.starts_with("http://")))
            {
                return Err(format!("{place}.url is an http(s) URL, not `{url}`"));
            }
            Ok(Source {
                reference: format!("{kind}:{reference}"),
                kind,
                url,
                title,
                native: None,
            })
        }
    }
}
