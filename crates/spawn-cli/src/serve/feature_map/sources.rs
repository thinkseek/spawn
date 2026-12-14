//! A capability's `sources` ([`sources_of`]) and release snapshot head reader.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::Path;

use rustix::fd::OwnedFd;
use rustix::fs::{CWD, Mode, OFlags};
use rustix::io::Errno;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::config::FeatureCoverageSource;
use crate::feature_landings::is_commit_id;

use super::fields::{optional_positive, optional_text, required_positive, required_text};
use super::model::{Native, Source};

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
        let source = parse_source(entry, &format!("{at}.sources[{index}]"), mission_id)?;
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
        if let Some(seen) = sources.iter_mut().find(|s| s.reference == source.reference) {
            seen.url = seen.url.take().or(source.url);
            seen.title = seen.title.take().or(source.title);
            continue;
        }
        sources.push(source);
    }
    Ok(sources)
}

fn check_allowed_fields(
    object: &Map<String, Value>,
    place: &str,
    kind: &str,
    allowed: &[&str],
) -> Result<(), String> {
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("{place} has an unknown field `{key}` for `{kind}`"));
    }
    Ok(())
}

fn parse_external_source(
    object: &Map<String, Value>,
    place: &str,
    kind: String,
    title: Option<String>,
) -> Result<Source, String> {
    check_allowed_fields(object, place, &kind, &["kind", "ref", "url", "title"])?;
    let reference = required_text(object, "ref", place)?;
    if reference.chars().count() > 300 || reference.chars().any(char::is_control) {
        return Err(format!(
            "{place}.ref is at most 300 characters, without control characters"
        ));
    }
    let url = optional_text(object, "url", place)?.filter(|u| !u.trim().is_empty());
    if let Some(u) = &url
        && (u.len() > 2000
            || u.chars().any(char::is_whitespace)
            || !(u.starts_with("https://") || u.starts_with("http://")))
    {
        return Err(format!("{place}.url is an http(s) URL, not `{u}`"));
    }
    Ok(Source {
        reference: format!("{kind}:{reference}"),
        kind,
        url,
        title,
        native: None,
    })
}

fn parse_source(entry: &Value, place: &str, mission_id: i64) -> Result<Source, String> {
    let object = entry
        .as_object()
        .ok_or_else(|| format!("{place} is an object with a `kind`"))?;
    let kind = required_text(object, "kind", place)?;
    if kind.len() > 40
        || !kind.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        || !kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err(format!(
            "{place}.kind is a lowercase word (letters, digits, - and _), not `{kind}`"
        ));
    }
    let title = optional_text(object, "title", place)?.filter(|t| !t.trim().is_empty());
    let (reference, native) = match kind.as_str() {
        "objective" | "verification" => {
            check_allowed_fields(
                object,
                place,
                &kind,
                &["kind", "mission", "objective", "title"],
            )?;
            let mission = optional_positive(object, "mission", place)?.unwrap_or(mission_id);
            if mission_id > 0 && mission != mission_id {
                return Err(format!(
                    "{place} names mission {mission}, not this map's mission {mission_id}"
                ));
            }
            let objective = u32::try_from(required_positive(object, "objective", place)?)
                .map_err(|_| format!("{place}.objective is a whole number from 1"))?;
            let native = if kind == "objective" {
                Native::Objective { mission, objective }
            } else {
                Native::Verification { mission, objective }
            };
            (format!("{kind}:{mission}/{objective:03}"), native)
        }
        "mission" | "task" | "deploy" => {
            let field = if kind == "deploy" {
                "event"
            } else {
                kind.as_str()
            };
            check_allowed_fields(object, place, &kind, &["kind", field, "title"])?;
            let id = required_positive(object, field, place)?;
            let native = match kind.as_str() {
                "mission" => Native::Mission(id),
                "task" => Native::Task(id),
                _ => Native::Deploy(id),
            };
            (format!("{kind}:{id}"), native)
        }
        _ => return parse_external_source(object, place, kind, title),
    };
    Ok(Source {
        reference,
        kind,
        url: None,
        title,
        native: Some(native),
    })
}

const MAX_COVERAGE_HEAD_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct ReleaseCoverageHead {
    #[serde(default)]
    snapshot_head: Option<String>,
    #[serde(default)]
    head: Option<String>,
}

pub(super) fn open_release_dir(
    snapshot_path: &Path,
) -> Result<(OwnedFd, &std::ffi::OsStr), String> {
    let release_dir = snapshot_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let coverage_name = snapshot_path.file_name().ok_or_else(|| {
        format!(
            "coverage snapshot path {} has no file name",
            snapshot_path.display()
        )
    })?;
    let dir_fd = rustix::fs::openat(
        CWD,
        release_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open release directory {}: {e}", release_dir.display()))?;
    Ok((dir_fd, coverage_name))
}

pub(super) fn open_release_file(
    dir_fd: &OwnedFd,
    name: impl rustix::path::Arg,
) -> Result<std::fs::File, Errno> {
    let fd = rustix::fs::openat(
        dir_fd,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(std::fs::File::from(fd))
}

pub(super) fn read_regular_file_bounded(
    file: std::fs::File,
    name: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let meta = file.metadata().map_err(|e| format!("stat {name}: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "{name} is not a regular file (symlinks, directories and other non-regular entries are refused by O_NOFOLLOW)"
        ));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "{name} is {} bytes; maximum allowed is {max_bytes}",
            meta.len()
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {name}: {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{name} exceeds {max_bytes} bytes"));
    }
    Ok(bytes)
}

pub(super) fn release_build_head(source: &FeatureCoverageSource) -> Option<String> {
    let FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } = source else {
        return None;
    };
    let (dir_fd, coverage_name) = open_release_dir(snapshot_path).ok()?;
    let file = open_release_file(&dir_fd, coverage_name).ok()?;
    let bytes = read_regular_file_bounded(file, "coverage", MAX_COVERAGE_HEAD_BYTES).ok()?;
    let parsed: ReleaseCoverageHead = (!bytes.is_empty())
        .then(|| serde_json::from_slice(&bytes).ok())
        .flatten()?;
    parsed
        .snapshot_head
        .as_deref()
        .or(parsed.head.as_deref())
        .map(str::trim)
        .filter(|head| is_commit_id(head))
        .map(str::to_string)
}
