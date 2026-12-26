//! Closed ADTs and zero-secret wire validation for unified subscription quota snapshots.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

macro_rules! quota_enum {
    ($(#[$meta:meta])* $name:ident, $label:literal { $($(#[$vmeta:meta])* $v:ident => $s:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name { $($(#[$vmeta])* $v {},)+ }
        impl_str_enum!($name, braced_parse { $($v => $s,)+ });
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(d)?;
                Self::parse(&raw)
                    .ok_or_else(|| serde::de::Error::custom(format!("invalid {}: {raw}", $label)))
            }
        }
    };
}

quota_enum!(
    /// Top-level two-category grouping for subscription and channel visibility.
    ChannelGroup, "channel group" {
        /// Core frontier subscriptions: Claude, Codex, and Google Antigravity.
        FrontierCore => "frontier_core",
        /// Other channels: standby pools, internal free, pay-as-you-go APIs, deprecated.
        Other => "other",
    }
);
quota_enum!(
    /// Four closed billing tiers separating cash spend from subscriptions and free pools.
    BillingTier, "billing tier" {
        /// Fixed monthly subscription tracked by remaining quota percentages.
        FixedSubscription => "fixed_subscription",
        /// Internal or company-provided free channel (e.g. Super-Relay, Ark Agent Plan).
        InternalFree => "internal_free",
        /// Pay-as-you-go metered API (e.g. Fireworks, Volcengine Ark, DeepSeek).
        PaygApi => "payg_api",
        /// External / non-owner API key isolated from owner totals.
        ExternalKey => "external_key",
    }
);
quota_enum!(
    /// Operational dispatch state of a quota or API channel.
    ChannelState, "channel state" {
        /// Active and eligible for production dispatch.
        Active => "active",
        /// Intentionally paused standby reserve (excluded from active averages).
        StandbyDisabled => "standby_disabled",
        /// Exhausted, expired, or permanently disabled channel.
        Deprecated => "deprecated",
    }
);
quota_enum!(
    /// Closed quota reset window kinds.
    QuotaWindowKind, "quota window kind" {
        /// Rolling 5-hour burst window.
        FiveHour => "five_hour",
        /// Rolling or fixed 7-day subscription window.
        Weekly => "weekly",
        /// Monthly allowance window.
        Monthly => "monthly",
    }
);

/// Maximum accounts allowed inside one external quota snapshot file.
pub const MAX_EXTRA_QUOTA_ACCOUNTS: usize = 64;
/// Maximum windows allowed on one account entry.
pub const MAX_EXTRA_QUOTA_WINDOWS: usize = 4;

/// One normalized remaining-percentage window on an external quota snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaExtraWindow {
    /// Window period (`five_hour` | `weekly` | `monthly`).
    pub kind: QuotaWindowKind,
    /// Remaining percentage (`0..=100`, already inverted from `used_ratio` by exporter).
    pub remaining_pct: u8,
    /// Optional Unix epoch ms when this window resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<i64>,
}

/// One zero-secret account quota record exported from an external gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaExtraAccount {
    /// Provider slug (`"codex"`, `"xai"`, `"cursor"`, `"fireworks"`, ...).
    pub provider: String,
    /// Model family bucket (`"codex"`, `"gemini"`, `"claude_gpt"`, `"grok"`, `"api"`).
    pub family: String,
    /// 16 lowercase hex chars derived locally via SHA-256; never raw email or token.
    pub account_fp: String,
    /// Pre-masked short label without `@domain` or credentials (e.g. `"q1***"`).
    pub account_label: String,
    /// Top-level two-category UI grouping.
    pub group: ChannelGroup,
    /// Closed four-tier billing class.
    pub billing_tier: BillingTier,
    /// Dispatch state.
    pub state: ChannelState,
    /// Whether this account is actively schedulable in the primary pool.
    #[serde(default)]
    pub active_schedulable: bool,
    /// Zero or more normalized percentage remaining windows.
    #[serde(default)]
    pub windows: Vec<QuotaExtraWindow>,
    /// Optional short non-secret note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Root wire contract for one zero-secret JSON file under `SPAWN_QUOTA_EXTRA_DIR`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaExtraSnapshot {
    /// Must equal `1`.
    pub schema_version: u32,
    /// Snapshot producer slug (e.g. `"vultr-astergate"`).
    pub source: String,
    /// Snapshot generation timestamp in Unix epoch ms.
    pub generated_at_ms: i64,
    /// Sanitized account entries.
    #[serde(default)]
    pub accounts: Vec<QuotaExtraAccount>,
}

/// Validate a 16-character lowercase hexadecimal account fingerprint.
#[must_use]
pub fn is_valid_account_fp(fp: &str) -> bool {
    fp.len() == 16
        && fp
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Validate a pre-masked account label (no `@`, `/`, whitespace, or secret prefixes).
#[must_use]
pub fn is_safe_masked_label(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    !label.is_empty()
        && label.len() <= 32
        && label.trim() == label
        && !label.contains(['@', '/', '\\'])
        && !["sk-", "ya29", "bearer"]
            .iter()
            .any(|p| lower.starts_with(p))
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"*-_.".contains(&b))
}

fn is_valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

impl QuotaExtraSnapshot {
    /// Enforce closed bounds and zero-secret field constraints.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.schema_version == 1
            && is_valid_slug(&self.source)
            && self.generated_at_ms > 0
            && self.accounts.len() <= MAX_EXTRA_QUOTA_ACCOUNTS
            && self.accounts.iter().all(|a| {
                is_valid_slug(&a.provider)
                    && is_valid_slug(&a.family)
                    && is_valid_account_fp(&a.account_fp)
                    && is_safe_masked_label(&a.account_label)
                    && a.windows.len() <= MAX_EXTRA_QUOTA_WINDOWS
                    && a.windows
                        .iter()
                        .all(|w| w.remaining_pct <= 100 && w.reset_at_ms.is_none_or(|ms| ms > 0))
                    && a.note
                        .as_deref()
                        .is_none_or(|n| n.len() <= 64 && !n.contains(['@', '\n', '\r']))
            })
    }
}
