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

/// Deduplicated channel entry returned on `GET /api/subscriptions` (`channels`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedChannel {
    /// Stable deduplicated channel identifier.
    pub id: String,
    /// Two-category UI grouping (`frontier_core` or `other`).
    pub group: ChannelGroup,
    /// Four-tier billing classification.
    pub billing_tier: BillingTier,
    /// Dispatch state (`active`, `standby_disabled`, or `deprecated`).
    pub state: ChannelState,
    /// Provider slug.
    pub provider: String,
    /// Model family bucket.
    pub family: String,
    /// Pre-masked display label.
    pub label: String,
    /// Optional 16-char lowercase hex account fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_fp: Option<String>,
    /// Fleet nodes or gateways sharing this channel.
    pub shared_nodes: Vec<String>,
    /// Always `true` so shared accounts are counted once across nodes.
    pub counted_once: bool,
    /// Whether this channel is included in active schedulable averages.
    pub active_schedulable: bool,
    /// Remaining weekly (or monthly) percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_pct: Option<u8>,
    /// Remaining 5-hour burst percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour_pct: Option<u8>,
    /// Unix epoch ms when the weekly (or monthly) window resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_reset_at_ms: Option<i64>,
    /// Unix epoch ms when the 5-hour window resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour_reset_at_ms: Option<i64>,
    /// Latest probe or snapshot timestamp in Unix epoch ms.
    pub last_probed_ms: i64,
    /// Optional short non-secret annotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Tightest active schedulable subscription bottleneck.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaBottleneck {
    /// Channel identifier of the tightest active subscription.
    pub id: String,
    /// Pre-masked display label.
    pub label: String,
    /// Remaining percentage on the tightest window (`0..=100`).
    pub remaining_pct: u8,
    /// Earliest known reset timestamp in Unix epoch ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<i64>,
}

/// Top-level 5-second summary returned on `GET /api/subscriptions` (`quota_summary`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaSummary {
    /// Mean weekly remaining percentage across active schedulable fixed subscriptions.
    pub active_weekly_pct: Option<f64>,
    /// Mean weekly remaining percentage across all non-deprecated percentage channels.
    pub all_weekly_pct: Option<f64>,
    /// Mean weekly remaining percentage across active frontier core subscriptions.
    pub frontier_active_weekly_pct: Option<f64>,
    /// Mean weekly remaining percentage across all live frontier core channels.
    pub frontier_all_weekly_pct: Option<f64>,
    /// Mean weekly remaining percentage across standby fixed subscriptions outside frontier core.
    pub other_standby_weekly_pct: Option<f64>,
    /// Count of active non-percentage channels (`internal_free` + `payg_api`).
    pub other_active_non_pct_count: usize,
    /// Tightest active schedulable subscription bottleneck, if any.
    pub bottleneck: Option<QuotaBottleneck>,
    /// Sorted list of stale node or external snapshot source identifiers.
    pub stale_sources: Vec<String>,
}

fn mean_pct(iter: impl Iterator<Item = u8>) -> Option<f64> {
    let (sum, n) = iter.fold((0u64, 0u64), |(s, c), v| (s + u64::from(v), c + 1));
    #[allow(clippy::cast_precision_loss)]
    (n > 0).then(|| ((sum * 10 + n / 2) / n) as f64 / 10.0)
}

/// Compute primary active vs secondary all-subscription summary from deduplicated channels.
#[must_use]
pub fn summarize_channels(channels: &[UnifiedChannel], stale_sources: Vec<String>) -> QuotaSummary {
    let active = |c: &UnifiedChannel| {
        matches!(c.state, ChannelState::Active {})
            && c.active_schedulable
            && matches!(c.billing_tier, BillingTier::FixedSubscription {})
    };
    let live = |c: &UnifiedChannel| {
        !matches!(c.state, ChannelState::Deprecated {})
            && matches!(
                c.billing_tier,
                BillingTier::FixedSubscription {} | BillingTier::ExternalKey {}
            )
    };
    let frontier = |c: &UnifiedChannel| matches!(c.group, ChannelGroup::FrontierCore {});
    let avg = |f: &dyn Fn(&UnifiedChannel) -> bool| {
        mean_pct(
            channels
                .iter()
                .filter(|c| f(c))
                .filter_map(|c| c.weekly_pct),
        )
    };
    let bottleneck = channels
        .iter()
        .filter(|c| active(c))
        .filter_map(|c| c.weekly_pct.map(|pct| (pct, c)))
        .min_by(|(pa, a), (pb, b)| pa.cmp(pb).then_with(|| a.id.cmp(&b.id)))
        .map(|(remaining_pct, c)| QuotaBottleneck {
            id: c.id.clone(),
            label: c.label.clone(),
            remaining_pct,
            reset_at_ms: c.weekly_reset_at_ms.or(c.five_hour_reset_at_ms),
        });
    QuotaSummary {
        active_weekly_pct: avg(&active),
        all_weekly_pct: avg(&live),
        frontier_active_weekly_pct: avg(&|c| frontier(c) && active(c)),
        frontier_all_weekly_pct: avg(&|c| frontier(c) && live(c)),
        other_standby_weekly_pct: avg(&|c| {
            !frontier(c)
                && matches!(c.state, ChannelState::StandbyDisabled {})
                && matches!(c.billing_tier, BillingTier::FixedSubscription {})
        }),
        other_active_non_pct_count: channels
            .iter()
            .filter(|c| {
                !frontier(c)
                    && matches!(c.state, ChannelState::Active {})
                    && matches!(
                        c.billing_tier,
                        BillingTier::InternalFree {} | BillingTier::PaygApi {}
                    )
            })
            .count(),
        bottleneck,
        stale_sources,
    }
}

/// Canonical two-category group classification from provider and model family.
#[must_use]
pub fn classify_channel_group(provider: &str, family: &str) -> ChannelGroup {
    let (p, f) = (provider.to_ascii_lowercase(), family.to_ascii_lowercase());
    let core_p = [
        "agy",
        "antigravity",
        "google",
        "gemini",
        "claude",
        "anthropic",
        "codex",
        "openai",
    ];
    if core_p.contains(&p.as_str()) || matches!(f.as_str(), "gemini" | "claude_gpt" | "codex") {
        ChannelGroup::FrontierCore {}
    } else {
        ChannelGroup::Other {}
    }
}

/// Canonical four-tier billing classification shared by Subscriptions and Cost views.
#[must_use]
pub fn classify_billing_tier(provider: &str, model: &str, is_external: bool) -> BillingTier {
    if is_external {
        return BillingTier::ExternalKey {};
    }
    let (p, m) = (provider.to_ascii_lowercase(), model.to_ascii_lowercase());
    let free = m.starts_with("model_api/")
        || m.starts_with("auto_model/")
        || m == "ark/kuka-t"
        || matches!(p.as_str(), "super-relay" | "ark-plan" | "ark_plan");
    if free {
        return BillingTier::InternalFree {};
    }
    let payg = m.starts_with("passthrough/")
        || m.starts_with("accounts/fireworks/")
        || m.starts_with("ark/")
        || ["fireworks", "volc", "deepseek", "xai"]
            .iter()
            .any(|k| p.contains(k))
        || p == "ark"
        || [
            "deepseek", "glm-", "coze-", "qwen", "kimi", "grok-", "doubao-",
        ]
        .iter()
        .any(|x| m.starts_with(x));
    if payg {
        BillingTier::PaygApi {}
    } else {
        BillingTier::FixedSubscription {}
    }
}
