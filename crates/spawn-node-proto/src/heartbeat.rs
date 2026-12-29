//! `POST /node/v1/heartbeat` (section 3.1) and its answer.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use spawn_core::node_proto::tier_watermarks_verified::{
    SpawnTierWatermarksMemoryFieldsState, spawn_tier_watermarks_validate_beat_memory,
    spawn_tier_watermarks_validate_scratch_budget,
};

use crate::codec::{is_build_sha, is_lower_hex, is_node_version};
use crate::envelope::is_job_id;
use crate::grant::SignedGrant;
use crate::json::{self, OrderedMap};
use crate::spec::Holds;
use crate::{Error, Limit, VERSION};

/// Suggested beat interval while idle.
pub const NEXT_BEAT_IDLE_MS: u64 = 30_000;
/// Maximum grants carried in one ack.
pub const MAX_GRANTS_PER_ANSWER: usize = 2;
/// Maximum `warm_bases` entries in a beat.
pub const MAX_WARM_BASES: usize = 4;
/// Optional `features` key advertising execution usage-source report support.
pub const FEATURE_USAGE_REPORT: &str = "usage-report";
/// Version of [`FEATURE_USAGE_REPORT`].
pub const FEATURE_USAGE_REPORT_VERSION: u64 = 1;
/// Maximum battery charge percentage (`0..=100`).
pub const MAX_BATTERY_PCT: u8 = 100;
/// Maximum true CPU busy utilization in tenths of a percent (`0..=1000`, where `1000 == 100.0%`).
pub const MAX_CPU_PCT_TENTHS: u16 = 1000;
/// Maximum remaining battery estimate in minutes.
pub const MAX_REMAINING_MINS: u32 = 999_999_999;
/// Maximum `disks` entries in a beat.
pub const MAX_BEAT_DISKS: usize = 8;
/// Maximum disk mount point length in bytes.
pub const MAX_MOUNT_POINT_LEN: usize = 256;
/// Maximum filesystem type length in bytes.
pub const MAX_FS_TYPE_LEN: usize = 32;
/// Maximum `unready_reasons` entries in a beat.
pub const MAX_UNREADY_REASONS: usize = 8;
/// Maximum paths in a `root_disk_misuse` advisory.
pub const MAX_MISUSED_PATHS: usize = 4;
/// Allowed node paths in a `root_disk_misuse` advisory.
pub const MISUSED_PATHS: [&str; 4] = ["agent_work_root", "cas", "tmpdir", "work_root"];
/// Largest release/upgrade sequence (`2^53 - 1`).
pub const MAX_UPGRADE_SEQ: u64 = crate::codec::MAX_SAFE - 1;
/// Maximum platform assets in one release offer.
pub const MAX_RELEASE_ASSETS: usize = 16;
/// Maximum release tag length.
pub const MAX_RELEASE_TAG_LEN: usize = 64;
/// Prefix of content-addressed release asset digests.
pub const ASSET_DIGEST_PREFIX: &str = "sha256:";
/// Maximum character length for a guardian beat activity string.
pub const MAX_GUARDIAN_ACTIVITY_CHARS: usize = 120;
/// Maximum byte length for a guardian beat error diagnostic.
pub const MAX_GUARDIAN_ERROR_LEN: usize = 256;
/// Maximum total candidates tracked by a node guardian pool.
pub const MAX_GUARDIAN_CANDIDATES: usize = 16;
/// Maximum candidate preview strings carried on one heartbeat.
pub const MAX_GUARDIAN_BEAT_CANDIDATES: usize = 8;
/// Maximum byte length of a single guardian candidate string or model identifier.
pub const MAX_GUARDIAN_CANDIDATE_LEN: usize = 128;
/// Maximum failed gate toolchain sync attempts accepted in a beat.
pub const MAX_GATE_TOOLCHAIN_ATTEMPTS: u64 = 10_000;
/// Maximum byte length for a gate toolchain offer URL.
pub const MAX_GATE_TOOLCHAIN_URL_LEN: usize = 512;
/// Maximum byte size for a gate toolchain bundle (4 GiB).
pub const MAX_GATE_TOOLCHAIN_SIZE: u64 = 4 << 30;
/// Maximum per-profile local quota entries carried in one beat.
pub const MAX_LOCAL_QUOTAS: usize = 8;

/// Zero-secret local CLI quota telemetry carried on `Beat::local_quotas`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalQuotaBeat {
    /// Engine (`"agy"` or `"codex"`), profile token, and model family (`"gemini"|"claude_gpt"|"codex"`).
    pub engine: String,
    /// Local profile slug (`"default"` or execution profile).
    pub profile: String,
    /// Model family bucket.
    pub family: String,
    /// Effective minimum remaining percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_pct: Option<u8>,
    /// Five-hour window remaining percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour_pct: Option<u8>,
    /// Weekly window remaining percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_pct: Option<u8>,
    /// Whether the bucket is disabled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    /// Earliest known reset timestamp in Unix epoch ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<i64>,
    /// Five-hour window reset timestamp in Unix epoch ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour_reset_at_ms: Option<i64>,
    /// Weekly window reset timestamp in Unix epoch ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_reset_at_ms: Option<i64>,
    /// Optional 16-hex cross-machine deduplication fingerprint (never raw email/token).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_fp: Option<String>,
    /// Optional pre-masked short account label without `@domain` (e.g. `"q1***"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    /// Probe timestamp in Unix epoch ms.
    pub probed_at_ms: i64,
}

impl LocalQuotaBeat {
    /// Validate closed vocabularies and numeric bounds.
    pub fn validate(&self) -> Result<(), Error> {
        let ok = matches!(self.engine.as_str(), "agy" | "codex")
            && (1..=64).contains(&self.profile.len())
            && self
                .profile
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            && matches!(self.family.as_str(), "gemini" | "claude_gpt" | "codex")
            && [self.remaining_pct, self.five_hour_pct, self.weekly_pct]
                .iter()
                .all(|p| p.is_none_or(|v| v <= 100))
            && [
                self.reset_at_ms,
                self.five_hour_reset_at_ms,
                self.weekly_reset_at_ms,
            ]
            .iter()
            .all(|ms| ms.is_none_or(|v| v >= 0))
            && self.account_fp.as_deref().is_none_or(|fp| {
                fp.len() == 16
                    && fp
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            && self.account_label.as_deref().is_none_or(|lbl| {
                !lbl.is_empty()
                    && lbl.len() <= 32
                    && !lbl.contains('@')
                    && lbl.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'*' | b'-' | b'_' | b'.')
                    })
            })
            && self.probed_at_ms > 0;
        crate::ensure_body(ok, "local_quotas")
    }
}

/// Gate toolchain lifecycle state reported by a node in a beat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateToolchainState {
    /// Target toolchain is installed and passes probe verification.
    Ready,
    /// Node is downloading, verifying, or extracting a toolchain offer.
    Syncing,
    /// Last sync or probe failed.
    Failed,
}

/// Closed vocabulary for why a gate toolchain sync or probe failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateToolchainReason {
    /// Downloading the toolchain tarball failed.
    DownloadFailed,
    /// Downloaded tarball digest or size mismatched the offer.
    HashMismatch,
    /// Extracting or activating the tarball failed.
    ExtractFailed,
    /// Pre-activation or live `bwrap`/PG probe failed.
    ProbeFailed,
    /// Installed toolchain drifted from the expected digest/probe.
    DriftDetected,
}

impl GateToolchainReason {
    /// Wire snake_case token.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::DownloadFailed => "download_failed",
            Self::HashMismatch => "hash_mismatch",
            Self::ExtractFailed => "extract_failed",
            Self::ProbeFailed => "probe_failed",
            Self::DriftDetected => "drift_detected",
        }
    }

    /// Human-readable diagnostic description.
    pub fn human(self) -> &'static str {
        match self {
            Self::DownloadFailed => "download failed",
            Self::HashMismatch => "hash mismatch",
            Self::ExtractFailed => "extract failed",
            Self::ProbeFailed => "probe failed",
            Self::DriftDetected => "drift detected",
        }
    }
}

/// Optional gate toolchain status reported in a [`Beat`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateToolchainBeat {
    /// Installed or attempted toolchain version tag (`<= 64` tag chars).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Installed bundle SHA-256 (64 lowercase hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Current toolchain lifecycle state.
    pub state: GateToolchainState,
    /// Offered toolchain sequence number (`1..=MAX_UPGRADE_SEQ`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Latest `bwrap`/PG toolchain probe SHA-256 (64 lowercase hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_sha256: Option<String>,
    /// Closed failure reason (required when `state == GateToolchainState::Failed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<GateToolchainReason>,
    /// Consecutive sync/probe failure attempts (`<= 10_000`).
    #[serde(default)]
    pub attempts: u64,
}

impl GateToolchainBeat {
    /// Validate gate toolchain beat fields and bounds.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            self.version
                .as_deref()
                .is_none_or(|v| is_tag_token(v, MAX_RELEASE_TAG_LEN)),
            "gate_toolchain.version",
        )?;
        crate::ensure_body(
            self.sha256.as_deref().is_none_or(|s| is_lower_hex(s, 64)),
            "gate_toolchain.sha256",
        )?;
        crate::ensure_body(
            self.seq.is_none_or(|s| (1..=MAX_UPGRADE_SEQ).contains(&s)),
            "gate_toolchain.seq",
        )?;
        crate::ensure_body(
            self.probe_sha256
                .as_deref()
                .is_none_or(|s| is_lower_hex(s, 64)),
            "gate_toolchain.probe_sha256",
        )?;
        crate::ensure_body(
            self.state != GateToolchainState::Failed || self.reason.is_some(),
            "gate_toolchain.reason",
        )?;
        crate::ensure_body(
            self.attempts <= MAX_GATE_TOOLCHAIN_ATTEMPTS,
            "gate_toolchain.attempts",
        )
    }
}

/// Optional gate toolchain auto-push offer carried in an [`Ack`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateToolchainOffer {
    /// Monotonic toolchain target sequence (`1..=MAX_UPGRADE_SEQ`).
    pub seq: u64,
    /// Target toolchain version tag (`<= 64` tag chars).
    pub version: String,
    /// HTTP(S) download URL for this node's platform bundle (`<= 512` bytes).
    pub url: String,
    /// Expected tarball SHA-256 (64 lowercase hex).
    pub sha256: String,
    /// Expected tarball byte size (`1..=MAX_GATE_TOOLCHAIN_SIZE`).
    pub size: u64,
}

fn is_toolchain_url(url: &str) -> bool {
    if url.len() > MAX_GATE_TOOLCHAIN_URL_LEN
        || url.bytes().any(|b| b <= b' ' || b == 0x7f)
        || url.chars().any(char::is_whitespace)
    {
        return false;
    }
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty()
}

impl GateToolchainOffer {
    /// Validate gate toolchain offer shape and bounds.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            (1..=MAX_UPGRADE_SEQ).contains(&self.seq),
            "gate_toolchain.seq",
        )?;
        crate::ensure_body(
            is_tag_token(&self.version, MAX_RELEASE_TAG_LEN),
            "gate_toolchain.version",
        )?;
        crate::ensure_body(is_toolchain_url(&self.url), "gate_toolchain.url")?;
        crate::ensure_body(is_lower_hex(&self.sha256, 64), "gate_toolchain.sha256")?;
        crate::ensure_body(
            (1..=MAX_GATE_TOOLCHAIN_SIZE).contains(&self.size),
            "gate_toolchain.size",
        )
    }
}

/// Closed 6-value reason for a guardian model failover or degradation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardianFallbackReason {
    /// Upstream API error (5xx / overloaded / unavailable).
    ApiError,
    /// Upstream rate limiting (HTTP 429 / too many requests).
    RateLimited,
    /// Local or upstream quota exhausted.
    QuotaExhausted,
    /// Authentication or authorization failure (401/403).
    AuthError,
    /// Binary missing or `terminal.run` failed at launch.
    LaunchFailed,
    /// Guardian process crashed or exited unexpectedly.
    ProcessCrashed,
}

impl GuardianFallbackReason {
    /// Wire snake_case token.
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::ApiError => "api_error",
            Self::RateLimited => "rate_limited",
            Self::QuotaExhausted => "quota_exhausted",
            Self::AuthError => "auth_error",
            Self::LaunchFailed => "launch_failed",
            Self::ProcessCrashed => "process_crashed",
        }
    }
}

/// Optional per-node guardian status and activity reported in a beat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardianBeat {
    /// Whether the per-node guardian is enabled on this node.
    #[serde(default)]
    pub enabled: bool,
    /// Guardian lifecycle state (`live|starting|restarting|degraded|disabled|standby`, plus legacy tokens).
    pub state: String,
    /// Optional lifecycle mode (`"resident"` or `"on_demand"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Canonical guardian agent identifier (e.g. `"agent_guardian_<node>"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Canonical guardian session identifier (e.g. `"session_guardian_<node>"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Node-local Herdr terminal identifier hosting the guardian.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_local: Option<String>,
    /// Agent runtime engine name (e.g. `"claude"`, `"codex"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Configured model identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Configured primary engine before any failover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_engine: Option<String>,
    /// Configured primary model before any failover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_model: Option<String>,
    /// Whether the active guardian is running on a fallback candidate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
    /// Closed reason for the latest failover or degradation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<GuardianFallbackReason>,
    /// Monotonic count of model failover switches since daemon start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switches: Option<u32>,
    /// Total candidates resolved in this node's guardian pool (`<= 16`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_size: Option<u16>,
    /// Candidates currently neither cooling nor quota-exhausted (`<= pool_size`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthy_candidates: Option<u16>,
    /// Preview of ordered pool candidates (`<= 8` printable ASCII strings).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<String>,
    /// Live OS process ID when running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Monotonic restart count since node daemon start.
    #[serde(default)]
    pub restarts: u64,
    /// Latest bounded non-secret error message, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Concise 1-line human-readable current activity (<= 120 chars).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    /// Bounded redacted tail lines from the live guardian terminal (`<= 8` lines, `<= 96` chars each).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_preview: Option<Vec<String>>,
    /// Unix millisecond timestamp of last guardian state update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<u64>,
}

impl GuardianBeat {
    /// Validate guardian beat fields, closed vocabularies, bounds, and NUL safety.
    pub fn validate(&self) -> Result<(), Error> {
        let state_ok = matches!(
            self.state.as_str(),
            "live"
                | "starting"
                | "restarting"
                | "degraded"
                | "disabled"
                | "standby"
                | "running"
                | "idle"
                | "recovering"
                | "stopped"
                | "error"
        );
        crate::ensure_body(state_ok, "guardian.state")?;
        crate::ensure_body(
            self.mode
                .as_deref()
                .is_none_or(|m| matches!(m, "resident" | "on_demand")),
            "guardian.mode",
        )?;
        crate::ensure_body(
            self.terminal_local
                .as_deref()
                .is_none_or(|t| t.is_empty() || crate::terminal_bridge::is_safe_local_terminal(t)),
            "guardian.terminal_local",
        )?;
        let bounded = |field: &Option<String>, max_len: usize| {
            field
                .as_deref()
                .is_none_or(|s| s.len() <= max_len && !crate::terminal_bridge::has_control(s))
        };
        crate::ensure_body(
            bounded(&self.agent_id, 128)
                && bounded(&self.session_id, 128)
                && bounded(&self.engine, 64)
                && bounded(&self.model, MAX_GUARDIAN_CANDIDATE_LEN)
                && bounded(&self.primary_engine, 64)
                && bounded(&self.primary_model, MAX_GUARDIAN_CANDIDATE_LEN)
                && bounded(&self.last_error, MAX_GUARDIAN_ERROR_LEN),
            "guardian.fields",
        )?;
        crate::ensure_body(
            self.fallback_reason.is_none() || self.fallback || self.state == "degraded",
            "guardian.fallback_reason",
        )?;
        let pool_sz = self.pool_size.unwrap_or(0);
        crate::ensure_body(
            usize::from(pool_sz) <= MAX_GUARDIAN_CANDIDATES
                && self
                    .healthy_candidates
                    .is_none_or(|h| h <= self.pool_size.unwrap_or(0)),
            "guardian.pool",
        )?;
        crate::ensure_body(
            self.candidates.len() <= MAX_GUARDIAN_BEAT_CANDIDATES
                && self.candidates.iter().all(|c| {
                    (1..=MAX_GUARDIAN_CANDIDATE_LEN).contains(&c.len())
                        && c.bytes().all(|b| (0x20..=0x7e).contains(&b))
                }),
            "guardian.candidates",
        )?;
        crate::ensure_body(
            self.activity.as_deref().is_none_or(|a| {
                !crate::terminal_bridge::has_control(a)
                    && a.chars().count() <= MAX_GUARDIAN_ACTIVITY_CHARS
            }),
            "guardian.activity",
        )?;
        crate::ensure_body(
            self.screen_preview.as_ref().is_none_or(|lines| {
                lines.len() <= crate::terminal_bridge::MAX_SCREEN_PREVIEW_LINES
                    && lines.iter().all(|line| {
                        !crate::terminal_bridge::has_control(line)
                            && line.chars().count() <= MAX_GUARDIAN_SCREEN_PREVIEW_LINE_CHARS
                    })
            }),
            "guardian.screen_preview",
        )
    }
}

/// Maximum per-line rune count for `GuardianBeat.screen_preview` (lockstep with Go `proto.MaxScreenPreviewLineChars`).
pub const MAX_GUARDIAN_SCREEN_PREVIEW_LINE_CHARS: usize = 96;

/// Node auto-upgrade phase reported in a beat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeState {
    /// Fetching, verifying, staging, or installing the offer.
    Upgrading,
    /// Upgrade failed and the node stayed on or reverted to the prior build.
    RolledBack,
}

/// Closed vocabulary for why an upgrade failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeReason {
    /// Fetching release assets failed.
    FetchFailed,
    /// Checksum or signature verification failed.
    VerifyFailed,
    /// New binary crashed repeatedly.
    CrashLoop,
    /// Upgrading node stopped beating within 120 s.
    NoBeat,
}

impl UpgradeReason {
    /// Wire snake_case token.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::FetchFailed => "fetch_failed",
            Self::VerifyFailed => "verify_failed",
            Self::CrashLoop => "crash_loop",
            Self::NoBeat => "no_beat",
        }
    }

    /// Human-readable rollout status text.
    pub fn human(self) -> &'static str {
        match self {
            Self::FetchFailed => "fetch failed",
            Self::VerifyFailed => "verify failed",
            Self::CrashLoop => "crash loop",
            Self::NoBeat => "no beat within 120 s",
        }
    }
}

/// Beat's optional auto-upgrade progress block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upgrade {
    /// Monotonic release sequence (`1..=MAX_UPGRADE_SEQ`).
    pub seq: u64,
    /// Current upgrade phase.
    pub state: UpgradeState,
    /// Target release build SHA (7..=64 lowercase hex).
    pub build_sha: String,
    /// Closed failure reason (required for [`UpgradeState::RolledBack`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<UpgradeReason>,
}

impl Upgrade {
    /// Validate upgrade shape and bounds.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body((1..=MAX_UPGRADE_SEQ).contains(&self.seq), "upgrade.seq")?;
        crate::ensure_body(is_build_sha(&self.build_sha), "upgrade.build_sha")?;
        crate::ensure_body(
            self.state != UpgradeState::RolledBack || self.reason.is_some(),
            "upgrade.reason",
        )
    }
}

/// Active fleet release offer carried in an [`Ack`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// Monotonic release sequence.
    pub seq: u64,
    /// Release tag (`v?[A-Za-z0-9._-]{1,64}`).
    pub tag: String,
    /// Release build SHA (7..=64 lowercase hex).
    pub build_sha: String,
    /// Platform key (`os/arch`) to `sha256:<64 hex>` asset digest.
    pub assets: OrderedMap<String>,
}

fn is_tag_token(text: &str, max_len: usize) -> bool {
    (1..=max_len).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl Release {
    /// Validate release shape and bounds.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body((1..=MAX_UPGRADE_SEQ).contains(&self.seq), "release.seq")?;
        crate::ensure_body(
            is_tag_token(
                self.tag.strip_prefix('v').unwrap_or(&self.tag),
                MAX_RELEASE_TAG_LEN,
            ),
            "release.tag",
        )?;
        crate::ensure_body(is_build_sha(&self.build_sha), "release.build_sha")?;
        let assets_ok = !self.assets.is_empty()
            && self.assets.0.len() <= MAX_RELEASE_ASSETS
            && self.assets.0.iter().all(|(platform, digest)| {
                platform.split_once('/').is_some_and(|(os, arch)| {
                    is_tag_token(os, MAX_RELEASE_TAG_LEN) && is_tag_token(arch, MAX_RELEASE_TAG_LEN)
                }) && digest
                    .strip_prefix(ASSET_DIGEST_PREFIX)
                    .is_some_and(|hex| is_lower_hex(hex, 64))
            });
        crate::ensure_body(assets_ok, "release.assets")
    }
}

/// Node scheduling state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    /// Available for grants.
    Idle,
    /// Running or holding active leases.
    Active,
    /// Finishing existing leases; refuses new grants.
    Draining,
}

/// Event that triggered a heartbeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    /// Initial beat right after node boot.
    Boot,
    /// Periodic scheduled beat.
    Timer,
    /// Execution slot freed up.
    SlotFree,
    /// Job result finished.
    Completed,
    /// Grant accepted or acted upon.
    Grant,
    /// Sync or artifact state update.
    Sync,
}

/// Informational execution phase of a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Fetching workspace inputs or artifacts.
    Fetching,
    /// Executing the job workload.
    Running,
    /// Collecting and hashing job outputs.
    Collecting,
}

/// Filesystem placement role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountRole {
    /// Root filesystem `/`.
    Root,
    /// Writable local data disk (L1).
    Data,
    /// Sized tmpfs/ramfs in RAM (L0).
    Memory,
    /// Read-only or boot filesystem.
    Other,
}

/// One filesystem reported in a beat's `disks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disk {
    /// Clean absolute mount path (`<= MAX_MOUNT_POINT_LEN`).
    pub mount_point: String,
    /// Filesystem type (`[A-Za-z0-9._-]`, `<= MAX_FS_TYPE_LEN`).
    pub fs_type: String,
    /// Placement role.
    pub role: MountRole,
    /// Mounted read-only (omitted when false).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// Total bytes.
    pub total_bytes: u64,
    /// Available bytes (`<= total_bytes`).
    pub avail_bytes: u64,
    /// Used percentage (`0..=100`).
    pub used_pct: u8,
}

/// Placement advisory when node paths live on `/` alongside a roomier data disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootDiskMisuse {
    /// 1..=4 sorted distinct entries from [`MISUSED_PATHS`].
    pub paths: Vec<String>,
    /// Recommended non-root data mount point.
    pub recommend: String,
}

fn is_mount_point(path: &str) -> bool {
    path.len() <= MAX_MOUNT_POINT_LEN
        && !path.chars().any(|c| c < ' ' || c == '\u{7f}')
        && (path == "/"
            || (path.starts_with('/')
                && path[1..]
                    .split('/')
                    .all(|seg| !matches!(seg, "" | "." | ".."))))
}

fn is_unready_reason(reason: &str) -> bool {
    let bytes = reason.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

fn sorted_distinct(items: &[String]) -> bool {
    items.windows(2).all(|pair| pair[0] < pair[1])
}

impl Disk {
    /// Validate disk metadata and bounds.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            is_mount_point(&self.mount_point)
                && is_tag_token(&self.fs_type, MAX_FS_TYPE_LEN)
                && (self.role == MountRole::Root) == (self.mount_point == "/")
                && !(self.role == MountRole::Data && self.read_only)
                && self.avail_bytes <= self.total_bytes
                && self.used_pct <= 100,
            "disks",
        )
    }
}

/// Free and total capacity units in a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pool {
    /// Available capacity units.
    pub free: u64,
    /// Total configured capacity units.
    pub total: u64,
}

/// Active lease held by a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// Leased job identifier.
    pub job_id: String,
    /// Monotonic lease epoch.
    pub lease_epoch: u64,
    /// Optional execution phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<Phase>,
    /// Elapsed runtime in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_s: Option<u64>,
}

/// Job identifier paired with a lease epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRef {
    /// Referenced job identifier.
    pub job_id: String,
    /// Referenced lease epoch.
    pub lease_epoch: u64,
}

/// Optional host power and battery telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerTelemetry {
    /// Connected to AC power.
    pub on_ac: bool,
    /// Remaining battery percentage (`0..=100`).
    #[serde(default)]
    pub battery_pct: Option<u8>,
    /// Battery currently charging.
    pub charging: bool,
    /// Estimated remaining runtime in minutes.
    #[serde(default)]
    pub remaining_mins: Option<u32>,
}

impl PowerTelemetry {
    /// Validate power telemetry bounds.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            self.battery_pct.is_none_or(|p| p <= MAX_BATTERY_PCT),
            "power.battery_pct",
        )?;
        crate::ensure_body(
            self.remaining_mins.is_none_or(|m| m <= MAX_REMAINING_MINS),
            "power.remaining_mins",
        )
    }
}

/// Heartbeat request body (`POST /node/v1/heartbeat`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Beat {
    /// Protocol version.
    pub v: u64,
    /// Logical cell identifier.
    pub cell_id: String,
    /// Node scheduling state.
    pub state: NodeState,
    /// 64-char hex SHA-256 of the node's active spec.
    pub spec_sha256: String,
    /// Remaining free/total capacity per pool.
    pub capacities: OrderedMap<Pool>,
    /// Ephemeral RAM tmpfs budget in MiB (L0).
    pub tmpfs_budget_mb: Pool,
    /// Optional scratch disk budget in MiB (L1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_budget_mb: Option<Pool>,
    /// Active job leases.
    #[serde(default)]
    pub leases: Vec<Lease>,
    /// Finished leases awaiting result ack.
    #[serde(default)]
    pub lease_results_pending: Vec<LeaseRef>,
    /// Up to [`MAX_WARM_BASES`] 40-char git base OIDs.
    #[serde(default)]
    pub warm_bases: Vec<String>,
    /// 1-minute host milli-load average.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load1_milli: Option<u64>,
    /// Optional true host CPU busy utilization in tenths of a percent (`0..=1000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_pct_tenths: Option<u16>,
    /// Optional power/battery telemetry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<PowerTelemetry>,
    /// Triggering event.
    pub edge: Edge,
    /// Optional daemon build SHA (7..=64 hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_sha: Option<String>,
    /// Optional daemon version string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_version: Option<String>,
    /// Sorted distinct unready reasons (only on `draining` beat).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unready_reasons: Vec<String>,
    /// Total RAM/cgroup memory in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_total_bytes: Option<u64>,
    /// Available RAM/cgroup memory in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_avail_bytes: Option<u64>,
    /// Ephemeral RAM budget in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral_ram_budget_bytes: Option<u64>,
    /// Host filesystems (up to [`MAX_BEAT_DISKS`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disks: Vec<Disk>,
    /// Optional root-disk misuse placement advisory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_disk_misuse: Option<RootDiskMisuse>,
    /// Optional auto-upgrade progress block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade: Option<Upgrade>,
    /// Optional per-node guardian health and activity block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guardian: Option<GuardianBeat>,
    /// Optional gate toolchain status block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_toolchain: Option<GateToolchainBeat>,
    /// Optional zero-secret local subscription quota readings (`<= MAX_LOCAL_QUOTAS`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_quotas: Vec<LocalQuotaBeat>,
}

impl Beat {
    /// Parse and validate a beat within the 4 KB cap.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > Limit::Beat.bytes() {
            return Err(Error::TooLarge {
                limit: Limit::Beat,
                size: bytes.len(),
            });
        }
        let beat: Self = json::parse(bytes)?;
        beat.validate()?;
        Ok(beat)
    }

    /// Validate all beat fields including hardware telemetry.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(self.v == VERSION, "v")?;
        crate::ensure_body(is_lower_hex(&self.spec_sha256, 64), "spec_sha256")?;
        crate::ensure_body(
            self.warm_bases.len() <= MAX_WARM_BASES
                && self.warm_bases.iter().all(|b| is_lower_hex(b, 40)),
            "warm_bases",
        )?;
        crate::ensure_body(
            self.leases
                .iter()
                .map(|l| &l.job_id)
                .chain(self.lease_results_pending.iter().map(|l| &l.job_id))
                .all(|id| is_job_id(id)),
            "job_id",
        )?;
        if let Some(power) = &self.power {
            power.validate()?;
        }
        crate::ensure_body(
            self.build_sha.as_deref().is_none_or(is_build_sha),
            "build_sha",
        )?;
        crate::ensure_body(
            self.node_version.as_deref().is_none_or(is_node_version),
            "node_version",
        )?;
        if let Some(upgrade) = &self.upgrade {
            upgrade.validate()?;
        }
        if let Some(guardian) = &self.guardian {
            guardian.validate()?;
        }
        if let Some(gate_toolchain) = &self.gate_toolchain {
            gate_toolchain.validate()?;
        }
        crate::ensure_body(self.local_quotas.len() <= MAX_LOCAL_QUOTAS, "local_quotas")?;
        self.local_quotas
            .iter()
            .try_for_each(LocalQuotaBeat::validate)?;
        self.validate_hardware()
    }

    /// Validate CPU utilization, memory, scratch budget, unready reasons, disks, and misuse advisory.
    pub fn validate_hardware(&self) -> Result<(), Error> {
        crate::ensure_body(
            self.cpu_pct_tenths.is_none_or(|t| t <= MAX_CPU_PCT_TENTHS),
            "cpu_pct_tenths",
        )?;
        let mem_ok = match (
            self.mem_total_bytes,
            self.mem_avail_bytes,
            self.ephemeral_ram_budget_bytes,
        ) {
            (None, None, None) => spawn_tier_watermarks_validate_beat_memory(
                SpawnTierWatermarksMemoryFieldsState::AllAbsent,
                0,
                0,
                0,
            ),
            (Some(t), Some(a), Some(b)) => {
                match (i64::try_from(t), i64::try_from(a), i64::try_from(b)) {
                    (Ok(ti), Ok(ai), Ok(bi)) => spawn_tier_watermarks_validate_beat_memory(
                        SpawnTierWatermarksMemoryFieldsState::AllPresent,
                        ti,
                        ai,
                        bi,
                    ),
                    _ => false,
                }
            }
            _ => spawn_tier_watermarks_validate_beat_memory(
                SpawnTierWatermarksMemoryFieldsState::Partial,
                0,
                0,
                0,
            ),
        };
        crate::ensure_body(mem_ok, "memory")?;
        crate::ensure_body(
            self.scratch_budget_mb.is_none_or(|s| {
                match (i64::try_from(s.free), i64::try_from(s.total)) {
                    (Ok(free), Ok(total)) => {
                        spawn_tier_watermarks_validate_scratch_budget(free, total)
                    }
                    _ => false,
                }
            }),
            "scratch_budget_mb",
        )?;
        crate::ensure_body(
            self.unready_reasons.len() <= MAX_UNREADY_REASONS
                && self.unready_reasons.iter().all(|r| is_unready_reason(r))
                && sorted_distinct(&self.unready_reasons)
                && (self.unready_reasons.is_empty() || self.state == NodeState::Draining),
            "unready_reasons",
        )?;
        crate::ensure_body(self.disks.len() <= MAX_BEAT_DISKS, "disks")?;
        for (at, disk) in self.disks.iter().enumerate() {
            disk.validate()?;
            crate::ensure_body(
                !self.disks[..at]
                    .iter()
                    .any(|d| d.mount_point == disk.mount_point),
                "disks",
            )?;
        }
        crate::ensure_body(
            self.root_disk_misuse.as_ref().is_none_or(|m| {
                !m.paths.is_empty()
                    && m.paths.len() <= MAX_MISUSED_PATHS
                    && m.paths.iter().all(|p| MISUSED_PATHS.contains(&p.as_str()))
                    && sorted_distinct(&m.paths)
                    && m.recommend != "/"
                    && m.recommend.starts_with('/')
                    && is_mount_point(&m.recommend)
            }),
            "root_disk_misuse",
        )
    }

    /// Serialize to JSON bytes, progressively trimming optional telemetry to fit 4 KB.
    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        let cap = Limit::Beat.bytes();
        let try_fit = |beat: &Beat| -> Option<Vec<u8>> {
            let bytes = json::to_vec(beat);
            (bytes.len() <= cap).then_some(bytes)
        };
        if let Some(bytes) = try_fit(self) {
            return Ok(bytes);
        }
        let mut lean = self.clone();
        for l in &mut lean.leases {
            (l.phase, l.elapsed_s) = (None, None);
        }
        if let Some(bytes) = try_fit(&lean) {
            return Ok(bytes);
        }
        if let Some(guardian) = lean.guardian.as_mut() {
            guardian.screen_preview = None;
        }
        if let Some(bytes) = try_fit(&lean) {
            return Ok(bytes);
        }
        if let Some(guardian) = lean.guardian.as_mut() {
            guardian.candidates.clear();
        }
        if let Some(bytes) = try_fit(&lean) {
            return Ok(bytes);
        }
        lean.disks.clear();
        lean.root_disk_misuse = None;
        lean.local_quotas.clear();
        if let Some(bytes) = try_fit(&lean) {
            return Ok(bytes);
        }
        if let Some(guardian) = lean.guardian.as_mut() {
            guardian.activity = None;
            guardian.last_error = None;
        }
        try_fit(&lean).ok_or_else(|| Error::TooLarge {
            limit: Limit::Beat,
            size: json::to_vec(&lean).len(),
        })
    }
}

/// Fenced lease reported in a heartbeat [`Ack`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fenced {
    /// Fenced job identifier.
    pub job_id: String,
    /// Rejected lease epoch.
    pub lease_epoch: u64,
    /// Reason the lease was fenced.
    pub reason: String,
}

/// Gateway acknowledgment to a heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    /// Protocol version (`1`).
    pub v: u64,
    /// Gateway clock timestamp in Unix milliseconds.
    pub server_time_ms: u64,
    /// Suggested delay before the next timer beat in milliseconds.
    pub next_beat_ms: u64,
    /// Lease expiration TTL in seconds.
    pub lease_ttl_s: u64,
    /// Whether the gateway requests a fresh `POST /node/v1/spec`.
    pub need_spec: bool,
    /// Cache/store holds the gateway instructs the node to sync.
    #[serde(default)]
    pub need_sync: Holds,
    /// Renewed active leases.
    #[serde(default)]
    pub renewed: Vec<LeaseRef>,
    /// Leases fenced by the ledger.
    #[serde(default)]
    pub fenced: Vec<Fenced>,
    /// Pending job results acknowledged by the ledger.
    #[serde(default)]
    pub acked_results: Vec<LeaseRef>,
    /// Signed work grants allocated to the node.
    #[serde(default)]
    pub grants: Vec<SignedGrant>,
    /// Whether the node should transition to [`NodeState::Draining`].
    pub drain: bool,
    /// Optional active release offer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<Release>,
    /// Optional advertised gateway capability map.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<BTreeMap<String, u64>>,
    /// Optional gate toolchain sync offer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_toolchain: Option<GateToolchainOffer>,
    /// Optional non-secret `SRW1` X25519 recipient public key (`srw1pub_...`) for verbatim raw session archival.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_archive_pubkey: Option<String>,
}

impl Ack {
    /// Parse and validate a heartbeat ack.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let ack: Self = json::parse(bytes)?;
        crate::ensure_body(ack.v == VERSION, "v")?;
        crate::ensure_body(ack.grants.len() <= MAX_GRANTS_PER_ANSWER, "grants")?;
        if let Some(release) = &ack.release {
            release.validate()?;
        }
        if let Some(gate_toolchain) = &ack.gate_toolchain {
            gate_toolchain.validate()?;
        }
        if let Some(pubkey) = ack.raw_archive_pubkey.as_deref() {
            crate::ensure_body(
                crate::raw_archive::is_valid_pubkey_str(pubkey),
                "raw_archive_pubkey",
            )?;
        }
        Ok(ack)
    }

    /// Serialize to canonical JSON bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        json::to_vec(self)
    }
}

#[cfg(test)]
#[path = "heartbeat_tests.rs"]
mod tests;

#[cfg(test)]
mod audit115_tests {
    use super::*;

    #[test]
    fn guardian_last_error_rejects_terminal_controls() {
        let mut guardian = GuardianBeat {
            enabled: true,
            state: "live".to_string(),
            mode: Some("resident".to_string()),
            agent_id: None,
            session_id: None,
            terminal_local: None,
            engine: None,
            model: None,
            primary_engine: None,
            primary_model: None,
            fallback: false,
            fallback_reason: None,
            switches: None,
            pool_size: None,
            healthy_candidates: None,
            candidates: Vec::new(),
            pid: None,
            restarts: 0,
            last_error: Some("\x1b]8;;https://evil\x07click\x1b]8;;\x07".to_string()),
            activity: None,
            screen_preview: None,
            updated_at_ms: None,
        };
        assert_eq!(guardian.validate(), Err(Error::Body("guardian.fields")));
        guardian.last_error = Some("ok\u{9b}31m".to_string());
        assert_eq!(guardian.validate(), Err(Error::Body("guardian.fields")));
        guardian.last_error = Some("plain UTF-8 diagnostic 中文".to_string());
        assert_eq!(guardian.validate(), Ok(()));
    }
}
