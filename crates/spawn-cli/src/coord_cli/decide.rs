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

    fn sample_decision() -> DecisionRecord {
        DecisionRecord {
            about: Subject::Fleet {},
            text: Text::<DECISION_CAP>::new("keep bwrap CAS mounts read-only")
                .expect("valid decision text"),
            supersedes: Supersedes::Nothing {},
        }
    }

    #[test]
    fn cas_mode_selects_best_effort_only_for_gateway_without_explicit_cas_dir() {
        assert_eq!(CasMode::for_invocation(None, false), CasMode::Required);
        assert_eq!(CasMode::for_invocation(Some("0"), false), CasMode::Required);
        assert_eq!(CasMode::for_invocation(Some("1"), true), CasMode::Required);
        assert_eq!(
            CasMode::for_invocation(Some("1"), false),
            CasMode::BestEffort
        );
    }

    #[test]
    fn required_mode_fails_before_store_record_when_cas_unavailable() {
        let decision = sample_decision();
        let store_called = Cell::new(false);
        let result = record_decision(
            &decision,
            CasMode::Required,
            || Err("read-only cas".to_string()),
            |_| {
                store_called.set(true);
                Ok(42)
            },
        );
        assert!(matches!(result, Err(ref msg) if msg == "read-only cas"));
        assert!(!store_called.get());
    }

    #[test]
    fn best_effort_mode_succeeds_without_writable_cas_and_writes_when_writable() {
        let decision = sample_decision();
        let expected_digest = decision.digest().expect("digest");

        // Missing/unopenable CAS inside bwrap succeeds with canonical digest.
        let (digest, event) = record_decision(
            &decision,
            CasMode::BestEffort,
            || Err("no cas mount".to_string()),
            |_| Ok(101),
        )
        .expect("gateway decide without CAS");
        assert_eq!(digest, expected_digest);
        assert_eq!(event, 101);

        // Writable scratch CAS gets populated best-effort.
        let scratch = std::env::temp_dir().join(format!(
            "spawn-decide-gateway-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.subsec_nanos())
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        let cas_dir = scratch.join("rw");
        let _ = spawn_cas::Store::open(&cas_dir).expect("init rw CAS");
        let (digest, event) = record_decision(
            &decision,
            CasMode::BestEffort,
            || ContextCas::open(&cas_dir),
            |_| Ok(202),
        )
        .expect("gateway decide with writable CAS");
        assert_eq!(digest, expected_digest);
        assert_eq!(event, 202);
        let cas = ContextCas::open(&cas_dir).expect("open scratch CAS");
        assert!(cas.get(&digest).expect("read cached decision").is_some());

        // Read-only CAS dir failing during `put` still succeeds in BestEffort mode.
        let ro_root = scratch.join("ro");
        let _ = spawn_cas::Store::open(&ro_root).expect("init ro CAS");
        let ro_cas = ContextCas::open(&ro_root).expect("open ro CAS");
        for sub in ["tmp", "objects", "access"] {
            std::fs::set_permissions(ro_root.join(sub), std::fs::Permissions::from_mode(0o555))
                .expect("chmod ro");
        }
        let (digest, event) =
            record_decision(&decision, CasMode::BestEffort, || Ok(ro_cas), |_| Ok(303))
                .expect("gateway decide ignores CAS put failure");
        assert_eq!(digest, expected_digest);
        assert_eq!(event, 303);

        for sub in ["tmp", "objects", "access"] {
            let _ =
                std::fs::set_permissions(ro_root.join(sub), std::fs::Permissions::from_mode(0o755));
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
