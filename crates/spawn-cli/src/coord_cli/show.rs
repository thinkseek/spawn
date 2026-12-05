//! `spawn context show <digest>`: one object of the context plane by its
//! digest, from the context store when it holds it, else rebuilt from the
//! log (a contract, a decision or a sealed handoff) and written back into
//! the store. Either way the bytes are checked against the digest before
//! anything is printed, and printed exactly, so `spawn context show
//! sha256:X | sha256sum` gives X back.

use std::io::Write;

use spawn_core::coord::Sha256;
use spawn_postgres::ContextRecord;

use crate::coord_store::cas::ContextCas;

/// Where shown bytes came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Found {
    /// The context store held them.
    Store,
    /// The log held the record; the store did not (evicted, never put, or
    /// no store here) and now does when `written_back`.
    Log { written_back: bool },
}

/// The bytes of `digest`, from `cas` when it holds them, else from the
/// record `log` finds (asked only on a miss), checked against `digest` and
/// written back into `cas`.
pub(crate) fn find(
    digest: &Sha256,
    cas: Option<&ContextCas>,
    log: impl FnOnce() -> Result<Option<ContextRecord>, String>,
) -> Result<(Vec<u8>, Found), String> {
    if let Some(cas) = cas
        && let Some(bytes) = cas.get(digest)?
    {
        return checked(digest, bytes).map(|bytes| (bytes, Found::Store));
    }
    let record = log()?.ok_or_else(|| {
        format!("no object {digest} in the context store, and no record of it in the log")
    })?;
    let bytes = checked(digest, record.encode().map_err(|error| error.to_string())?)?;
    let written_back = match cas {
        Some(cas) => cas.put_bytes(&bytes)? == *digest,
        None => false,
    };
    Ok((bytes, Found::Log { written_back }))
}

/// `bytes`, refused unless their digest is `digest`.
fn checked(digest: &Sha256, bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    let actual = Sha256::of(&bytes);
    if actual == *digest {
        Ok(bytes)
    } else {
        Err(format!(
            "the bytes found for {digest} hash to {actual}: refused"
        ))
    }
}

/// `spawn context show <digest> [--cas-dir <dir>]`.
pub(crate) fn show(rest: &[String]) -> Result<i32, String> {
    let Some((word, tail)) = rest.split_first() else {
        return Err(super::CONTEXT_USAGE.to_string());
    };
    let digest: Sha256 = word
        .parse()
        .map_err(|error| format!("{word}: {error}\n{}", super::CONTEXT_USAGE))?;
    let flags = crate::Flags::parse(tail)?;
    // No store here is a miss, not an error: the log still has the record.
    let cas =
        ContextCas::locate(flags.get("cas-dir").as_deref()).and_then(|dir| ContextCas::open(&dir));
    let missing = cas.as_ref().err().cloned();
    let (bytes, found) = find(&digest, cas.as_ref().ok(), || {
        crate::open_store()?
            .context_record(&digest)
            .map_err(|error| error.to_string())
    })?;
    match (found, missing) {
        (Found::Log { .. }, Some(why)) => {
            eprintln!("spawn: {digest} rebuilt from the log; not written back ({why})");
        }
        (Found::Log { written_back: true }, None) => {
            eprintln!(
                "spawn: {digest} rebuilt from the log and written back into the context store"
            );
        }
        _ => {}
    }
    std::io::stdout()
        .write_all(&bytes)
        .map_err(|error| format!("write {digest}: {error}"))?;
    Ok(0)
}
