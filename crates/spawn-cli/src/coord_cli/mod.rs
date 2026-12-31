//! Shared context plane CLI (`spawn task contract`, `spawn decide`, `spawn context ...`).

mod decide;
mod export_chain;
pub(crate) mod intent_cmd;
mod preflight;
pub(crate) mod revision;

#[cfg(test)]
use self as show;
#[cfg(test)]
use self::revision as input;

#[cfg(test)]
pub(crate) mod bundle_tests;
#[cfg(test)]
mod guard_tests;
#[cfg(test)]
mod intent_tests;
#[cfg(test)]
mod tests;

use std::io::{Read, Write};
use std::path::Path;
use std::process::Stdio;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use spawn_core::coord::{
    Canonical, ChainBundle, ContextBundle, Invariant, Sha256, TrustPolicy, verify_chain,
};
use spawn_postgres::ContextRecord;

pub(crate) use self::export_chain::{
    TaskChainVerifyError, configured_trust_policy, persist_verified_chain_bundle,
    verify_mission_chain_classified, verify_task_chain, verify_task_chain_classified,
};
#[cfg(test)]
pub(crate) use self::export_chain::{
    test_ed25519_public_key, test_ed25519_sign_b64u, with_test_trust_anchors_env,
    with_test_trust_policy,
};
pub(crate) use self::revision::{ContractFile, assign_contracted};
use crate::coord_store::cas::ContextCas;
use crate::coord_store::keys::{load_trust_policy, verify_ed25519_raw};

pub(crate) const MAX_CHAIN_BUNDLE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_REGISTRY_BYTES: usize = 16 * 1024 * 1024;

pub(crate) const DECIDE_USAGE: &str = "usage: spawn decide --about mission:N|task:N|fleet (--text <text|-> | --text-file <path>) [--supersedes <digest>] [--cas-dir <dir>]
      (records a decision of the supervisor or the owner, decision.recorded: at most 2 KiB of
       text, about a mission or a task that exists, or the fleet; --supersedes names a recorded
       decision still in force, which it replaces. Its canonical spawn-context-v1 bytes go into
       the D6 store's context namespace (--cas-dir: that store, else SPAWN_D6_CAS_DIR or
       <SPAWN_WORKSPACE_ROOT>/.d6/cas). The same decision again is the record already made.
       Prints {digest, event})";

pub(crate) const CONTEXT_USAGE: &str = "usage: spawn context show <digest> [--cas-dir <dir>]
       spawn context export-chain --tasks <id1[,id2,...]> [--cas-dir <dir>]
       spawn context verify-chain --trust-anchors <file> <file|->
       spawn context preflight [--contract <file>] [--protected <file>] [--touched <p1,p2,...>] [--repo-root <dir>] [--git-base <ref>] [--intent <file|->]
       spawn context intent check [--require-leaf-oracles] [--json] <file|->
       spawn context intent adversarial-brief (--node <id> <file|-> | --task <id>) [--json]
       spawn context intent witness-from-delivery [--report <file|->] [--since <time>] [--until <time>] [--mission N] [--format dsl|json] [--json]
      (show: prints the coordination object sha256:<hex> byte for byte, its spawn-context-v1
       bytes: from the D6 store's context namespace, or, when it is not there, rebuilt from
       the log (a contract, a decision or a sealed handoff) and written back. The bytes are
       checked against the digest before they are printed; a digest nothing holds is an error.
       export-chain: assembles a ChainBundle JSON from PG contracts, handoffs, signed acceptance
       records, D6 Merkle diffs/sources, and protected lists for `verify-chain`.
       verify-chain: stateless verification of a chain bundle JSON against --trust-anchors,
       exiting 0 on receipt or 1 on violations.
       preflight: offline coordination, contract, intent, ADR-013, and crate-impact check,
       exiting 0 when clear or 1 on violations.
       intent: checks .intent/JSON specs, builds stripped blind adversarial briefs, and turns
       delivery outcome anomalies into counterexample witnesses)";

pub(crate) const VERIFY_CHAIN_USAGE: &str =
    "usage: spawn context verify-chain --trust-anchors <file> <file|->
      (checks a chain bundle JSON for continuity, Merkle diff & scope, signed Ed25519
       attestation against --trust-anchors, proof integrity, and ADR-013 env hygiene;
       prints {ok, receipt|violations} and exits 0 when valid or 1 when refused)";

// --- Shared IO & JSON Helpers ---

pub(crate) fn read_capped(reader: impl Read, cap: usize, what: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read {what}: {error}"))?;
    if bytes.len() > cap {
        return Err(format!("{what} is at most {cap} bytes"));
    }
    Ok(bytes)
}

pub(crate) fn parse_json_capped<T: DeserializeOwned>(
    bytes: &[u8],
    cap: usize,
    what: &str,
) -> Result<T, String> {
    if bytes.len() > cap {
        return Err(format!(
            "{what} is at most {cap} bytes, not {}",
            bytes.len()
        ));
    }
    serde_json::from_slice(bytes).map_err(|error| format!("{what} JSON refused: {error}"))
}

#[rustfmt::skip]
pub(crate) fn read_regular_file_capped(path: &Path, cap: usize, what: &str) -> std::io::Result<Vec<u8>> {
    let flags = rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC;
    let bad = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file");
    let file = match rustix::fs::open(path, flags, rustix::fs::Mode::empty()) {
        Ok(fd) => std::fs::File::from(fd), Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => return Err(bad()), Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.file_type().is_file() { return Err(bad()); }
    let (mut bytes, limit) = (Vec::new(), u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1));
    file.take(limit).read_to_end(&mut bytes).map_err(|e| std::io::Error::new(e.kind(), format!("read {what}: {e}")))?;
    if bytes.len() > cap { return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{what} is at most {cap} bytes"))); }
    Ok(bytes)
}

#[rustfmt::skip]
pub(crate) fn git_capture_bounded(root: Option<&Path>, args: &[&str], cap: usize) -> Result<Vec<u8>, String> {
    let (rendered, mut cmd) = (args.join(" "), crate::sources::controller_git());
    if let Some(root) = root { cmd.arg("-C").arg(root); }
    cmd.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "core.attributesFile=/dev/null"]).args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("git {rendered}: {e}"))?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else { return Err(format!("git {rendered}: no output pipes")); };
    let err_reader = std::thread::spawn(move || { let mut err = Vec::new(); let _ = stderr.take(65_536).read_to_end(&mut err); err });
    let (mut out, limit) = (Vec::new(), u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1));
    let read = stdout.take(limit).read_to_end(&mut out);
    if read.is_err() || out.len() > cap {
        let _ = child.kill(); let _ = child.wait(); let _ = err_reader.join();
        return Err(format!("git {rendered}: stdout is over {cap} bytes"));
    }
    let status = child.wait().map_err(|e| format!("git {rendered}: {e}"))?;
    let err = err_reader.join().unwrap_or_default();
    if !status.success() { return Err(format!("git {rendered}: {}", String::from_utf8_lossy(&err).trim())); }
    Ok(out)
}

pub(crate) fn read_json_capped<T: DeserializeOwned>(
    path: &Path,
    cap: usize,
    what: &str,
) -> Result<T, String> {
    let bytes = read_regular_file_capped(path, cap, what)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    parse_json_capped(&bytes, cap, what).map_err(|error| format!("{}: {error}", path.display()))
}

pub(super) fn read_source_capped(source: &str, cap: usize, what: &str) -> Result<Vec<u8>, String> {
    if source == "-" {
        read_capped(std::io::stdin().lock(), cap, what)
    } else {
        read_regular_file_capped(Path::new(source), cap, what)
            .map_err(|error| format!("read {source}: {error}"))
    }
}

pub(super) fn print_json(value: &impl Serialize) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_default()
    );
}

// --- Command Entrypoints ---

pub(crate) fn context_command(rest: &[String]) -> Result<i32, String> {
    match rest.split_first() {
        Some((verb, tail)) if verb == "show" => show_command(tail),
        Some((verb, tail)) if verb == "export-chain" => export_chain::command(tail),
        Some((verb, tail)) if verb == "verify-chain" => verify_chain_command(tail),
        Some((verb, tail)) if verb == "preflight" => preflight::command(tail),
        Some((verb, tail)) if verb == "intent" => intent_cmd::command(tail),
        _ => Err(CONTEXT_USAGE.to_string()),
    }
}

pub(crate) fn decide_command(rest: &[String]) -> Result<i32, String> {
    decide::command(rest)
}

pub(crate) fn task_contract_command(rest: &[String]) -> Result<i32, String> {
    let Some((word, tail)) = rest.split_first() else {
        return Err(
            "usage: spawn task contract <id> [--contract-file <path>] [--cas-dir <dir>]".into(),
        );
    };
    let task: i64 = word
        .parse()
        .ok()
        .filter(|task| *task > 0)
        .ok_or_else(|| format!("spawn task contract: <id> is a task id, not {word}"))?;
    let flags = crate::Flags::parse(tail)?;
    flags.reject_unknown(&["contract-file", "cas-dir"])?;
    let file = ContractFile::from_flags(&flags)?;
    let store = crate::open_store()?;
    let cas = revision::open_cas(&flags)?;
    let held = store
        .task_contract_held(task)
        .map_err(|error| error.to_string())?;
    let answer = match (file, held) {
        (Some(file), held) => {
            let (mission, rev, prior) = if let Some(held) = &held {
                (
                    held.contract.mission,
                    held.revision
                        .checked_add(1)
                        .ok_or("no revision follows the last")?,
                    Some(&held.contract),
                )
            } else {
                let mission = store
                    .task_mission(task)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| format!("no task {task}"))?;
                (mission, 1, None)
            };
            let plan = revision::plan(&store, Some(cas.root()), mission, &file, prior)?;
            let written = revision::write_revision(&store, &cas, task, rev, &file, &plan)
                .map_err(revision::Refusal::message)?;
            json!({ "task": task, "contract": written.view() })
        }
        (None, Some(held)) => {
            repin_held_contract(&cas, task, &held.contract)?;
            json!({
                "task": task,
                "revision": held.revision,
                "digest": held.digest.to_string(),
                "contract": held.contract,
            })
        }
        (None, None) => return Err(format!("task {task} has no contract")),
    };
    print_json(&answer);
    Ok(0)
}

fn repin_held_contract(
    cas: &ContextCas,
    task: i64,
    contract: &spawn_core::coord::TaskContract,
) -> Result<(), String> {
    let bundle_digest = contract.context.bundle;
    let mut pinned = vec![cas.put(contract)?, bundle_digest];
    pinned.extend(contract.invariants.iter().filter_map(|inv| match inv {
        Invariant::ProtectedPathsUntouched { list } => Some(*list),
        _ => None,
    }));
    let bytes = cas
        .get(&bundle_digest)?
        .ok_or_else(|| format!("bundle {bundle_digest} missing"))?;
    let bundle =
        ContextBundle::decode(&bytes).map_err(|e| format!("bundle {bundle_digest}: {e}"))?;
    pinned.extend(bundle.facts.iter().chain(&bundle.decisions).copied());
    cas.pin_task(task, &pinned)
}

// --- `spawn context show` ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Found {
    Store,
    Log { written_back: bool },
}

pub(crate) fn find(
    digest: &Sha256,
    cas: Option<&ContextCas>,
    log: impl FnOnce() -> Result<Option<ContextRecord>, String>,
) -> Result<(Vec<u8>, Found), String> {
    let checked = |bytes: Vec<u8>| {
        let actual = Sha256::of(&bytes);
        if actual == *digest {
            Ok(bytes)
        } else {
            Err(format!(
                "the bytes found for {digest} hash to {actual}: refused"
            ))
        }
    };
    if let Some(cas) = cas
        && let Some(bytes) = cas.get(digest)?
    {
        return checked(bytes).map(|b| (b, Found::Store));
    }
    let record = log()?.ok_or_else(|| {
        format!("no object {digest} in the context store, and no record of it in the log")
    })?;
    let bytes = checked(record.encode().map_err(|error| error.to_string())?)?;
    let written_back = cas.is_some_and(|cas| cas.put_bytes(&bytes).is_ok_and(|put| put == *digest));
    Ok((bytes, Found::Log { written_back }))
}

fn show_command(rest: &[String]) -> Result<i32, String> {
    let Some((word, tail)) = rest.split_first() else {
        return Err(CONTEXT_USAGE.to_string());
    };
    let digest: Sha256 = word
        .parse()
        .map_err(|error| format!("{word}: {error}\n{CONTEXT_USAGE}"))?;
    let flags = crate::Flags::parse(tail)?;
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

// --- `spawn context verify-chain` ---

pub(crate) fn verify_bytes(bytes: &[u8], trust: &TrustPolicy) -> Result<(i32, Value), String> {
    let bundle: ChainBundle = parse_json_capped(bytes, MAX_CHAIN_BUNDLE_BYTES, "a chain bundle")?;
    match verify_chain(&bundle, trust, verify_ed25519_raw) {
        Ok(receipt) => Ok((0, json!({ "ok": true, "receipt": receipt }))),
        Err(violations) => Ok((1, json!({ "ok": false, "violations": violations }))),
    }
}

fn verify_chain_command(rest: &[String]) -> Result<i32, String> {
    let (mut trust_anchors, mut source): (Option<String>, Option<String>) = (None, None);
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        let anchor = if let Some(val) = arg.strip_prefix("--trust-anchors=") {
            Some(val.to_string())
        } else if arg == "--trust-anchors" {
            Some(
                iter.next()
                    .ok_or_else(|| {
                        format!("--trust-anchors requires a path\n{VERIFY_CHAIN_USAGE}")
                    })?
                    .clone(),
            )
        } else {
            None
        };
        if let Some(val) = anchor {
            if trust_anchors.replace(val).is_some() {
                return Err(format!("duplicate --trust-anchors\n{VERIFY_CHAIN_USAGE}"));
            }
        } else if arg != "-" && arg.starts_with('-') {
            return Err(format!("unknown flag {arg}\n{VERIFY_CHAIN_USAGE}"));
        } else if source.replace(arg.clone()).is_some() {
            return Err(VERIFY_CHAIN_USAGE.to_string());
        }
    }
    let anchors = trust_anchors
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("--trust-anchors <file> is required\n{VERIFY_CHAIN_USAGE}"))?;
    let input = source.ok_or_else(|| VERIFY_CHAIN_USAGE.to_string())?;
    let trust = load_trust_policy(Path::new(&anchors))?;
    let bytes = read_source_capped(&input, MAX_CHAIN_BUNDLE_BYTES, "a chain bundle")?;
    let (code, answer) = verify_bytes(&bytes, &trust)?;
    print_json(&answer);
    Ok(code)
}

#[cfg(test)]
#[rustfmt::skip]
mod io_tests {
    use super::*;
    #[test]
    fn capped_readers_and_git_reject_symlinks_and_bound_output() {
        let sc = crate::test_scratch::TestScratch::new("coord", "io");
        let (target, link) = (sc.path().join("target.json"), sc.path().join("link.json"));
        std::fs::write(&target, br#"{"ok":1}"#).unwrap();
        assert_eq!(read_regular_file_capped(&target, 64, "it").unwrap(), br#"{"ok":1}"#);
        assert_eq!(read_json_capped::<serde_json::Value>(&target, 64, "it").unwrap()["ok"], 1);
        assert!(read_regular_file_capped(&target, 2, "it").is_err());
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for path in [&link, sc.path()] { assert!(read_regular_file_capped(path, 64, "it").is_err()); assert!(read_json_capped::<serde_json::Value>(path, 64, "it").is_err()); }
        assert!(read_source_capped(link.to_str().unwrap(), 64, "it").is_err() && read_source_capped(target.to_str().unwrap(), 64, "it").is_ok());
        let (log, wrapper) = (sc.path().join("args"), sc.path().join("git.sh"));
        std::fs::write(&wrapper, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ndd if=/dev/zero bs=1024 count=64 2>/dev/null\n", log.display())).unwrap();
        std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        crate::sources::set_test_git_bin(Some(wrapper));
        let result = git_capture_bounded(Some(Path::new(".")), &["show", "x"], 1024);
        crate::sources::set_test_git_bin(None);
        assert!(result.is_err());
        let logged = std::fs::read_to_string(&log).unwrap();
        for want in ["-C", "show", "x", "core.fsmonitor=false", "core.hooksPath=/dev/null", "core.attributesFile=/dev/null"] { assert!(logged.lines().any(|line| line == want), "missing {want}"); }
    }
}
