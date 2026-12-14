//! `spawn decide`: a decision of the supervisor or the owner, recorded
//! (`decision.recorded`, through `spawn_decision_record`) instead of left as
//! a transcript line, and its canonical bytes put in the context store so a
//! worker or a node reads it by digest.

use std::io::Read;

use serde_json::json;
use spawn_core::coord::{
    Canonical, DECISION_CAP, DecisionRecord, RECORD_CAP, Sha256, Subject, Supersedes, Text,
};

use super::contracted::open_cas;
use super::input::read_capped;
use crate::Flags;
use crate::coord_store::cas::ContextCas;

/// What `--about` names: `mission:N`, `task:N` or `fleet`.
pub(crate) fn subject(text: &str) -> Result<Subject, String> {
    let id = |raw: &str| {
        raw.parse::<i64>()
            .map_err(|_| format!("--about {text}: `{raw}` is not a number"))
    };
    match text.split_once(':') {
        None if text == "fleet" => Ok(Subject::Fleet {}),
        Some(("mission", raw)) => Ok(Subject::Mission { id: id(raw)? }),
        Some(("task", raw)) => Ok(Subject::Task { id: id(raw)? }),
        _ => Err(format!("--about is mission:N, task:N or fleet, not {text}")),
    }
}

/// What `--supersedes` names: nothing, or a recorded decision's digest.
pub(crate) fn supersedes(text: Option<&str>) -> Result<Supersedes, String> {
    text.map_or(Ok(Supersedes::Nothing {}), |raw| {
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

/// Whether writing `decision` to local CAS is mandatory or best-effort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CasMode {
    /// Non-gateway invocations and explicit `--cas-dir` require local CAS.
    Required,
    /// `SPAWN_GATEWAY=1` inside `bwrap` without `--cas-dir` treats Postgres as
    /// authoritative and ignores unavailable or read-only local CAS.
    BestEffort,
}

impl CasMode {
    pub(crate) fn for_invocation(gateway_env: Option<&str>, explicit_cas_dir: bool) -> Self {
        if gateway_env == Some("1") && !explicit_cas_dir {
            Self::BestEffort
        } else {
            Self::Required
        }
    }
}

/// Record `decision` in Postgres and store its canonical bytes in local CAS
/// according to `mode`, returning `(digest, event_id)`.
pub(crate) fn record_decision(
    decision: &DecisionRecord,
    mode: CasMode,
    open_local_cas: impl FnOnce() -> Result<ContextCas, String>,
    record_in_store: impl FnOnce(&DecisionRecord) -> Result<i64, String>,
) -> Result<(Sha256, i64), String> {
    match mode {
        CasMode::Required => {
            let cas = open_local_cas()?;
            let event = record_in_store(decision)?;
            let digest = cas.put(decision)?;
            Ok((digest, event))
        }
        CasMode::BestEffort => {
            let digest = decision.digest().map_err(|error| error.to_string())?;
            let event = record_in_store(decision)?;
            if let Ok(cas) = open_local_cas() {
                let _ = cas.put(decision);
            }
            Ok((digest, event))
        }
    }
}

/// `spawn decide --about ... (--text <text|-> | --text-file <path>)
/// [--supersedes <digest>] [--cas-dir <dir>]`: prints `{digest, event}`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let flags = Flags::parse(rest)?;
    let decision = decision(&flags, &mut std::io::stdin().lock())?;
    let mode = CasMode::for_invocation(
        crate::config::env_value("SPAWN_GATEWAY").as_deref(),
        flags.get("cas-dir").is_some(),
    );
    let store = crate::open_store()?;
    let (digest, event) = record_decision(
        &decision,
        mode,
        || open_cas(&flags),
        |record| {
            store
                .decision_record(record)
                .map_err(|error| format!("decide: {error}"))
        },
    )?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({ "digest": digest.to_string(), "event": event }))
            .unwrap_or_default()
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;

    use super::{CasMode, record_decision};
    use crate::coord_store::cas::ContextCas;
    use spawn_core::coord::{Canonical, DECISION_CAP, DecisionRecord, Subject, Supersedes, Text};

    #[test]
    fn decide_cas_mode_required_and_best_effort_matrix() {
        for (gw, explicit, want) in [
            (None, false, CasMode::Required),
            (Some("0"), false, CasMode::Required),
            (Some("1"), true, CasMode::Required),
            (Some("1"), false, CasMode::BestEffort),
        ] {
            assert_eq!(CasMode::for_invocation(gw, explicit), want);
        }
        let dec = DecisionRecord {
            about: Subject::Fleet {},
            text: Text::<DECISION_CAP>::new("keep bwrap CAS mounts read-only").expect("txt"),
            supersedes: Supersedes::Nothing {},
        };
        let want_dig = dec.digest().expect("dig");

        // Required fails before store write when CAS unavailable.
        let called = Cell::new(false);
        assert_eq!(
            record_decision(
                &dec,
                CasMode::Required,
                || Err("read-only cas".into()),
                |_| {
                    called.set(true);
                    Ok(42)
                }
            ),
            Err("read-only cas".into())
        );
        assert!(!called.get());

        // BestEffort succeeds without CAS, caches when writable, and ignores read-only put failure.
        assert_eq!(
            record_decision(
                &dec,
                CasMode::BestEffort,
                || Err("no cas".into()),
                |_| Ok(101)
            )
            .expect("no cas"),
            (want_dig, 101)
        );
        let scratch = std::env::temp_dir().join(format!(
            "spawn-decide-gw-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos())
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        let (rw, ro) = (scratch.join("rw"), scratch.join("ro"));
        let _ = spawn_cas::Store::open(&rw).expect("rw");
        assert_eq!(
            record_decision(
                &dec,
                CasMode::BestEffort,
                || ContextCas::open(&rw),
                |_| Ok(202)
            )
            .expect("rw"),
            (want_dig, 202)
        );
        assert!(
            ContextCas::open(&rw)
                .expect("open")
                .get(&want_dig)
                .expect("g")
                .is_some()
        );

        let _ = spawn_cas::Store::open(&ro).expect("ro");
        let ro_cas = ContextCas::open(&ro).expect("open ro");
        for sub in ["tmp", "objects", "access"] {
            std::fs::set_permissions(ro.join(sub), std::fs::Permissions::from_mode(0o555))
                .expect("ro");
        }
        assert_eq!(
            record_decision(&dec, CasMode::BestEffort, || Ok(ro_cas), |_| Ok(303)).expect("ro"),
            (want_dig, 303)
        );
        for sub in ["tmp", "objects", "access"] {
            let _ = std::fs::set_permissions(ro.join(sub), std::fs::Permissions::from_mode(0o755));
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
