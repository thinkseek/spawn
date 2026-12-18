//! Opt-in loopback bridge mirroring verified `AgentReturn` Git bundles and optional
//! Ed25519-signed change COBs into local Graft (`/api/v1/spawn/repos/.../ingest-bundle`).

use std::fmt::Write as _;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use spawn_core::authority::{FencingToken, FencingVerdict, NodeAuthority};
use spawn_core::node_proto::result::AgentReturn;
use spawn_postgres::RemoteAgentCompleted;
use zeroize::Zeroizing;

#[cfg(test)]
#[path = "graft_bridge_tests.rs"]
mod tests;

pub(super) const URL_ENV: &str = "SPAWN_GRAFT_URL";
pub(super) const REPO_ENV: &str = "SPAWN_GRAFT_REPO";
pub(super) const TOKEN_FILE_ENV: &str = "SPAWN_GRAFT_TOKEN_FILE";
pub(super) const SIGNING_KEY_FILE_ENV: &str = "SPAWN_GRAFT_SIGNING_KEY_FILE";

pub(super) struct MirrorInput<'a> {
    pub(super) source: &'a str,
    pub(super) task_id: i64,
    pub(super) job: &'a RemoteAgentCompleted,
    pub(super) actor: &'a str,
    pub(super) title: &'a str,
    pub(super) returned: &'a AgentReturn,
    pub(super) bundle_path: Option<&'a Path>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct BundleIngestResponse {
    pub(super) fencing_verdict: FencingVerdict,
    pub(super) change: Value,
    #[serde(default)]
    pub(super) cob_ref: String,
}

pub(super) fn mirror_agent_return(
    lookup: &dyn Fn(&str) -> Option<String>,
    input: &MirrorInput<'_>,
) {
    match deliver_to_graft(lookup, input) {
        Ok(Some(r)) => println!(
            "spawn: task #{}: graft mirror #{} mergeability={} touched={} cob={}",
            input.task_id,
            r.change["number"].as_u64().unwrap_or(0),
            r.change["mergeability"]["kind"]
                .as_str()
                .unwrap_or("unknown"),
            r.change["touched_paths"].as_array().map_or(0, Vec::len),
            r.cob_ref
        ),
        Ok(None) => {}
        Err(why) => eprintln!(
            "spawn: task #{}: graft mirror skipped ({why})",
            input.task_id
        ),
    }
}

pub(super) fn deliver_to_graft(
    lookup: &dyn Fn(&str) -> Option<String>,
    input: &MirrorInput<'_>,
) -> Result<Option<BundleIngestResponse>, String> {
    let env = |k| lookup(k).filter(|v| !v.trim().is_empty());
    let (Some(raw_url), Some(bundle_path)) = (env(URL_ENV), input.bundle_path) else {
        return Ok(None);
    };
    let (owner, name) = resolve_repo_slug(env(REPO_ENV).as_deref(), input.source)?;
    let tok = env(TOKEN_FILE_ENV)
        .map(|p| read_secret(Path::new(p.trim()), TOKEN_FILE_ENV))
        .transpose()?;
    let bytes = std::fs::read(bundle_path).map_err(|e| format!("read bundle: {e}"))?;
    let epoch = u64::try_from(input.job.lease_epoch).unwrap_or(1).max(1);
    let authority = FencingToken {
        holder: NodeAuthority {
            node_id: input.job.node.clone(),
            boot_id: input.job.job_id.clone(),
        },
        lease_epoch: epoch,
    };
    let mut req = json!({
        "owner": owner, "name": name, "task_id": input.task_id.to_string(), "title": input.title,
        "target_branch": "main", "base_oid": input.returned.base, "head_oid": input.returned.head,
        "bundle_sha256": input.returned.bundle_sha256,
        "bundle_base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
        "authority": authority, "actor": input.actor,
    });
    if let Some(p) = env(SIGNING_KEY_FILE_ENV) {
        let key = read_secret(Path::new(p.trim()), SIGNING_KEY_FILE_ENV)?;
        req["signed_change"] = sign_change_cob(&key, &owner, &name, input, epoch)?;
    }
    let body = serde_json::to_vec(&req).map_err(|e| format!("encode request: {e}"))?;
    let path = format!("/api/v1/spawn/repos/{owner}/{name}/ingest-bundle");
    let raw = crate::integrate::remote::loopback_post_json(
        &raw_url,
        URL_ENV,
        &path,
        tok.as_deref().map(String::as_str),
        &body,
    )?;
    serde_json::from_slice(&raw)
        .map(Some)
        .map_err(|e| format!("decode graft response: {e}"))
}

pub(super) fn resolve_repo_slug(
    explicit: Option<&str>,
    source: &str,
) -> Result<(String, String), String> {
    let s = source.trim().trim_end_matches('/').trim_end_matches(".git");
    let raw = explicit
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            ["https://", "http://", "ssh://"]
                .into_iter()
                .find_map(|p| s.strip_prefix(p))
                .and_then(|r| r.split_once('/').map(|(_, p)| p))
                .or_else(|| {
                    s.split_once(':')
                        .filter(|(l, _)| l.contains('@'))
                        .map(|(_, p)| p)
                })
                .unwrap_or("")
        });
    let mut parts = raw.trim_matches('/').trim_end_matches(".git").split('/');
    let (Some(o), Some(n), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!(
            "cannot derive <owner>/<repo> from {source}; set {REPO_ENV}"
        ));
    };
    let ok = |v: &str| {
        !v.is_empty()
            && !matches!(v, "." | "..")
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if ok(o) && ok(n) {
        Ok((o.to_string(), n.to_string()))
    } else {
        Err(format!("invalid graft repo slug {o}/{n}"))
    }
}

fn read_secret(path: &Path, env_name: &str) -> Result<Zeroizing<String>, String> {
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
        .bits()
        .cast_signed();
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|e| format!("{env_name} {}: {e}", path.display()))?;
    let m = f.metadata().map_err(|e| format!("{env_name}: {e}"))?;
    if !m.file_type().is_file()
        || m.len() == 0
        || m.len() > 4096
        || !matches!(m.mode() & 0o7777, 0o400 | 0o600)
    {
        return Err(format!("{env_name}: must be non-empty 0400/0600 file"));
    }
    let mut raw = Zeroizing::new(String::new());
    f.read_to_string(&mut raw)
        .map_err(|e| format!("{env_name}: {e}"))?;
    let s = raw.trim().to_string();
    if s.is_empty() || s.contains(['\r', '\n', '\0']) {
        return Err(format!("{env_name}: invalid control bytes"));
    }
    Ok(Zeroizing::new(s))
}

pub(super) fn sign_change_cob(
    seed_hex: &str,
    owner: &str,
    name: &str,
    input: &MirrorInput<'_>,
    seq: u64,
) -> Result<Value, String> {
    let bytes = seed_hex.trim().as_bytes();
    if bytes.len() != 64 {
        return Err("signing key must be 64 hex chars".to_string());
    }
    let mut seed = Zeroizing::new([0_u8; 32]);
    for (i, p) in bytes.chunks_exact(2).enumerate() {
        seed[i] = u8::from_str_radix(std::str::from_utf8(p).map_err(|_| "bad utf8")?, 16)
            .map_err(|_| "bad hex")?;
    }
    let kp = Ed25519KeyPair::from_seed_unchecked(seed.as_ref()).map_err(|_| "bad ed25519 seed")?;
    let (pk, repo, id, ts) = (
        encode_hex(kp.public_key().as_ref()),
        format!("{owner}/{name}"),
        format!("spawn-{}", input.task_id),
        utc_rfc3339(SystemTime::now()),
    );
    let payload = json!({ "base_oid": input.returned.base, "change_id": id, "head_oid": input.returned.head, "source_ref": format!("refs/changes/spawn-{}/head", input.task_id), "target_branch": "main", "title": input.title });
    let hash = encode_hex(&Sha256::digest(
        serde_json::to_vec(&payload).map_err(|e| format!("encode cob: {e}"))?,
    ));
    let sig = encode_hex(
        kp.sign(format!("graft:cob:v1|1|change|{repo}|{id}|{seq}|{pk}|{ts}|{hash}").as_bytes())
            .as_ref(),
    );
    Ok(
        json!({ "version": 1, "kind": "change", "repo": repo, "id": id, "seq": seq, "author_pub_key": pk, "author_id": input.actor, "timestamp": ts, "payload": payload, "signature": sig }),
    )
}

pub(super) fn encode_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

pub(super) fn utc_rfc3339(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rem) = (i64::try_from(secs / 86_400).unwrap_or(0), secs % 86_400);
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (
        doy - (153 * mp + 2) / 5 + 1,
        if mp < 10 { mp + 3 } else { mp - 9 },
    );
    format!(
        "{:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        yoe + era * 400 + i64::from(m <= 2),
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}
