//! `spawn decide`: a decision of the supervisor or the owner, recorded
//! (`decision.recorded`, through `spawn_decision_record`) instead of left as
//! a transcript line, and its canonical bytes put in the context store so a
//! worker or a node reads it by digest.

use std::io::Read;

use serde_json::json;
use spawn_core::coord::{
    DECISION_CAP, DecisionRecord, RECORD_CAP, Sha256, Subject, Supersedes, Text,
};

use super::contracted::open_cas;
use super::input::read_capped;
use crate::Flags;

/// What `--about` names: `mission:N`, `task:N` or `fleet`.
pub(crate) fn subject(text: &str) -> Result<Subject, String> {
    let id = |raw: &str| {
        raw.parse::<i64>()
            .map_err(|_| format!("--about {text}: `{raw}` is not a number"))
    };
    match text.split_once(':') {
        None if text == "fleet" => Ok(Subject::Fleet),
        Some(("mission", raw)) => Ok(Subject::Mission { id: id(raw)? }),
        Some(("task", raw)) => Ok(Subject::Task { id: id(raw)? }),
        _ => Err(format!("--about is mission:N, task:N or fleet, not {text}")),
    }
}

/// What `--supersedes` names: nothing, or a recorded decision's digest.
pub(crate) fn supersedes(text: Option<&str>) -> Result<Supersedes, String> {
    text.map_or(Ok(Supersedes::Nothing), |raw| {
        raw.parse::<Sha256>()
            .map(|digest| Supersedes::Decision { digest })
            .map_err(|error| format!("--supersedes {raw}: {error}"))
    })
}

/// The decision `flags` describe, its text read from `--text` (`-`: from
/// `stdin`) or `--text-file`.
pub(crate) fn decision(flags: &Flags, stdin: &mut impl Read) -> Result<DecisionRecord, String> {
    let about = subject(
        &flags
            .get("about")
            .ok_or("--about mission:N|task:N|fleet is required")?,
    )?;
    let text = match (flags.get("text"), flags.get("text-file")) {
        (Some(_), Some(_)) => return Err("use either --text or --text-file, not both".to_string()),
        (Some(text), None) if text == "-" => utf8(read_capped(stdin, RECORD_CAP, "--text -")?)?,
        (Some(text), None) => text,
        (None, Some(path)) => {
            let file = std::fs::File::open(&path)
                .map_err(|error| format!("read --text-file {path}: {error}"))?;
            utf8(read_capped(file, RECORD_CAP, "--text-file")?)?
        }
        (None, None) => return Err("--text <text|-> or --text-file <path> is required".to_string()),
    };
    let text = Text::<DECISION_CAP>::new(text.trim_end())
        .map_err(|error| format!("a decision's text: {error}"))?;
    Ok(DecisionRecord {
        about,
        text,
        supersedes: supersedes(flags.get("supersedes").as_deref())?,
    })
}

/// A decision's text from its bytes.
fn utf8(bytes: Vec<u8>) -> Result<String, String> {
    String::from_utf8(bytes).map_err(|error| format!("a decision's text is not UTF-8: {error}"))
}

/// `spawn decide --about ... (--text <text|-> | --text-file <path>)
/// [--supersedes <digest>] [--cas-dir <dir>]`: prints `{digest, event}`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let flags = Flags::parse(rest)?;
    let decision = decision(&flags, &mut std::io::stdin().lock())?;
    let cas = open_cas(&flags)?;
    let store = crate::open_store()?;
    let event = store
        .decision_record(&decision)
        .map_err(|error| format!("decide: {error}"))?;
    let digest = cas.put(&decision)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({ "digest": digest.to_string(), "event": event }))
            .unwrap_or_default()
    );
    Ok(0)
}
