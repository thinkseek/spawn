//! Opt-in loopback bridge mirroring verified `AgentReturn` Git bundles and optional
//! Ed25519-signed change COBs into local Graft (`/api/v1/spawn/repos/.../ingest-bundle`).

use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use spawn_core::authority::{FencingToken, FencingVerdict, NodeAuthority};
use spawn_core::node_proto::result::AgentReturn;
use spawn_postgres::RemoteAgentCompleted;
use zeroize::Zeroizing;

use crate::integrate::remote::{
    GRAFT_CONFIG_ENV, GraftConfig, GraftRepoMode, graft_change_id, load_graft_config,
    loopback_get_json, loopback_post_json, resolve_graft_source_slug,
};

#[cfg(test)]
#[path = "graft_bridge_tests.rs"]
mod tests;

pub(super) const REVISION_EPOCH_STRIDE: u64 = 1_000_000;

/// Git bundle unbundle failures that mean Graft's mirror has not fetched the
/// bundle's base commit/ref yet, rather than the bundle being corrupt.
const PREREQUISITE_MISSING_MARKERS: &[&str] = &[
    "Repository lacks these prerequisite commits",
    "The bundle requires this ref",
];

/// One short bounded wait after asking Graft to refresh its mirror before the
/// single retry. The refresh endpoint fetches synchronously, so this only
/// covers bookkeeping propagation; it keeps the loop thread blocked briefly.
const PREREQUISITE_REFRESH_BACKOFF: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MirrorRefresh {
    /// `POST /shadow/sync`: force-mirror the upstream of a shadow repo.
    ShadowSync,
    /// `POST /peer/sync`: lossless reconcile of a primary repo with its upstream.
    PeerSync,
}

impl MirrorRefresh {
    fn suffix(self) -> &'static str {
        match self {
            Self::ShadowSync => "shadow/sync",
            Self::PeerSync => "peer/sync",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::ShadowSync => "shadow sync",
            Self::PeerSync => "peer sync",
        }
    }
}

fn prerequisite_missing(error: &str) -> bool {
    PREREQUISITE_MISSING_MARKERS
        .iter()
        .any(|marker| error.contains(marker))
}

/// Best-effort extraction of the 40-hex commits git names as missing. Graft
/// wraps git's stderr in a JSON `error` string (newlines escaped), but the OIDs
/// are plain hex runs; boundary checks keep a substring of a longer digest.
fn missing_prerequisite_oids(error: &str) -> Vec<String> {
    let mut oids = Vec::new();
    let bytes = error.as_bytes();
    let mut i = 0;
    while i + 40 <= bytes.len() {
        let run = &bytes[i..i + 40];
        if run.iter().all(u8::is_ascii_hexdigit)
            && (i == 0 || !bytes[i - 1].is_ascii_hexdigit())
            && (i + 40 == bytes.len() || !bytes[i + 40].is_ascii_hexdigit())
        {
            let oid = std::str::from_utf8(run)
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !oids.contains(&oid) {
                oids.push(oid);
            }
            i += 40;
        } else {
            i += 1;
        }
    }
    oids
}

fn missing_base_summary(input: &MirrorInput<'_>, error: &str) -> String {
    let mut oids = missing_prerequisite_oids(error);
    if !oids.iter().any(|oid| oid == &input.returned.base) {
        oids.insert(0, input.returned.base.clone());
    }
    oids.join(", ")
}

/// Read Graft's own repo mode so the refresh call matches it. `shadow/sync`
/// force-mirrors and can roll back a primary repo's local lands, so a primary
/// repo must use `peer/sync`. Falls back to the Spawn-side config mode when the
/// detail endpoint is unavailable (older server, token scope, transient error).
fn choose_refresh(
    cfg: &GraftConfig,
    configured_mode: GraftRepoMode,
    owner: &str,
    name: &str,
) -> MirrorRefresh {
    let detail_path = format!("/api/v1/repos/{owner}/{name}");
    let discovered = loopback_get_json(
        &cfg.url,
        GRAFT_CONFIG_ENV,
        &detail_path,
        cfg.token.as_deref().map(String::as_str),
    )
    .ok()
    .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
    .and_then(|v| v.get("mode").and_then(Value::as_str).map(str::to_owned));
    match discovered.as_deref() {
        Some("primary") => MirrorRefresh::PeerSync,
        Some(mode) if mode.starts_with("shadow_") => MirrorRefresh::ShadowSync,
        // Unknown mode or unavailable detail endpoint: use the Spawn config.
        Some(_) | None => match configured_mode {
            GraftRepoMode::Primary {} => MirrorRefresh::PeerSync,
            _ => MirrorRefresh::ShadowSync,
        },
    }
}

fn post_mirror_refresh(
    cfg: &GraftConfig,
    endpoint: MirrorRefresh,
    owner: &str,
    name: &str,
) -> Result<(), String> {
    let path = format!("/api/v1/repos/{owner}/{name}/{}", endpoint.suffix());
    let body = serde_json::to_vec(&json!({})).map_err(|e| format!("encode refresh: {e}"))?;
    loopback_post_json(
        &cfg.url,
        GRAFT_CONFIG_ENV,
        &path,
        cfg.token.as_deref().map(String::as_str),
        &body,
    )?;
    Ok(())
}

/// POST the ingest bundle, refreshing Graft's mirror and retrying once when
/// Graft reports a missing prerequisite commit. A bundle whose base just
/// landed on the Spawn mirror can race Graft's background fetch, so its
/// dp-repo lacks the commit and `git bundle unbundle` returns 400. Other
/// failures, and a second prerequisite failure, are returned immediately:
/// at most one refresh and one retry per task revision.
fn post_ingest_with_refresh(
    cfg: &GraftConfig,
    path: &str,
    body: &[u8],
    input: &MirrorInput<'_>,
    configured_mode: GraftRepoMode,
    owner: &str,
    name: &str,
) -> Result<Vec<u8>, String> {
    let token = cfg.token.as_deref().map(String::as_str);
    let mut refresh: Option<MirrorRefresh> = None;
    loop {
        match loopback_post_json(&cfg.url, GRAFT_CONFIG_ENV, path, token, body) {
            Ok(raw) => {
                if let Some(endpoint) = refresh {
                    eprintln!(
                        "spawn: task #{}: graft mirror ingested after {} refresh",
                        input.task_id,
                        endpoint.label()
                    );
                }
                return Ok(raw);
            }
            Err(error) => {
                if refresh.is_none() && prerequisite_missing(&error) {
                    let missing = missing_base_summary(input, &error);
                    eprintln!(
                        "spawn: task #{}: graft mirror lacks prerequisite {missing}; \
                         refreshing Graft mirror and retrying once",
                        input.task_id
                    );
                    let endpoint = choose_refresh(cfg, configured_mode, owner, name);
                    match post_mirror_refresh(cfg, endpoint, owner, name) {
                        Ok(()) => {
                            refresh = Some(endpoint);
                            std::thread::sleep(PREREQUISITE_REFRESH_BACKOFF);
                            continue;
                        }
                        Err(refresh_error) => {
                            return Err(format!(
                                "{error}; missing prerequisite {missing}; Graft mirror \
                                 refresh via /{} failed: {refresh_error}",
                                endpoint.suffix()
                            ));
                        }
                    }
                }
                if let Some(endpoint) = refresh {
                    let missing = missing_base_summary(input, &error);
                    return Err(format!(
                        "{error}; missing prerequisite {missing} still absent after {} \
                         refresh and one retry",
                        endpoint.label()
                    ));
                }
                return Err(error);
            }
        }
    }
}

/// Combine task revision round and per-job lease epoch into a strictly monotonic
/// per-task Graft fencing epoch so re-dispatched revisions never regress below an
/// earlier job's lease epoch while preserving raw `lease_epoch` on revision 0.
pub(super) fn fencing_epoch(task_revisions: i32, lease_epoch: i64) -> u64 {
    let rev = u64::try_from(task_revisions).unwrap_or(0);
    let lease = u64::try_from(lease_epoch).unwrap_or(1).max(1);
    rev.saturating_mul(REVISION_EPOCH_STRIDE)
        .saturating_add(lease)
}

pub(super) struct MirrorInput<'a> {
    pub(super) source: &'a str,
    pub(super) task_id: i64,
    pub(super) task_revisions: i32,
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
    let raw = lookup(GRAFT_CONFIG_ENV).filter(|v| !v.trim().is_empty());
    let (Some(cfg_path), Some(bundle_path)) = (raw, input.bundle_path) else {
        return Ok(None);
    };
    let cfg = load_graft_config(&cfg_path)?;
    let Some((owner, name)) = resolve_graft_source_slug(input.source) else {
        return Ok(None);
    };
    let configured_mode = cfg.mode_for(&owner, &name);
    if matches!(configured_mode, GraftRepoMode::Off {}) {
        return Ok(None);
    }
    let bytes = std::fs::read(bundle_path).map_err(|e| format!("read bundle: {e}"))?;
    let epoch = fencing_epoch(input.task_revisions, input.job.lease_epoch);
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
    if let Some(key) = cfg.signing_key.as_deref() {
        req["signed_change"] = sign_change_cob(key, &owner, &name, input, epoch)?;
    }
    let body = serde_json::to_vec(&req).map_err(|e| format!("encode request: {e}"))?;
    let path = format!("/api/v1/spawn/repos/{owner}/{name}/ingest-bundle");
    let raw = post_ingest_with_refresh(&cfg, &path, &body, input, configured_mode, &owner, &name)?;
    let resp: BundleIngestResponse =
        serde_json::from_slice(&raw).map_err(|e| format!("decode graft response: {e}"))?;
    // Best-effort issue lease held by the Spawn service token (`ttl_seconds=3600`).
    // When `spawn-integrate` re-pushes `change-id=spawn-{task_id}` under the same token
    // before landing, Graft's `auto_release_for_change` releases this lease on merge.
    if let Some(num) = resp.change["number"].as_i64().filter(|&n| n > 0) {
        let lease_body = json!({
            "scope_kind": "issue",
            "scope_value": format!("#{num}"),
            "ttl_seconds": 3600,
        });
        if let Ok(encoded) = serde_json::to_vec(&lease_body)
            && let Err(why) = loopback_post_json(
                &cfg.url,
                GRAFT_CONFIG_ENV,
                &format!("/api/v1/repos/{owner}/{name}/leases"),
                cfg.token.as_deref().map(String::as_str),
                &encoded,
            )
        {
            eprintln!(
                "spawn: task #{}: graft lease #{num} skipped ({why})",
                input.task_id
            );
        }
    }
    Ok(Some(resp))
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
        graft_change_id(input.task_id),
        utc_rfc3339(SystemTime::now()),
    );
    let payload = json!({ "base_oid": input.returned.base, "change_id": id, "head_oid": input.returned.head, "source_ref": format!("refs/changes/{id}/head"), "target_branch": "main", "title": input.title });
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
