//! Wire types for `POST /node/v1/usage` batched hourly node token buckets.

use serde::{Deserialize, Serialize};
use spawn_core::node_proto::{Error, Limit, json};

/// Signed node route for hourly usage bucket uploads.
pub const NODE_USAGE_PATH: &str = "/node/v1/usage";
/// Maximum hourly buckets carried in one upload.
pub const MAX_USAGE_BUCKETS: usize = 256;
/// One UTC hour in milliseconds.
pub const HOUR_MS: i64 = 3_600_000;

/// One cumulative UTC-hour token bucket for `(source, model)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeUsageBucket {
    /// Usage source (`claude` | `codex` | `agy` | `t3` | `astergate`).
    pub source: String,
    /// Model identifier (`1..=160` printable chars).
    pub model: String,
    /// UTC-hour-aligned bucket timestamp in Unix epoch ms.
    pub bucket_ms: i64,
    /// Cumulative message count in the bucket.
    pub messages: i64,
    /// Cumulative uncached input tokens.
    pub input_tokens: i64,
    /// Cumulative output tokens.
    pub output_tokens: i64,
    /// Cumulative cache-write tokens.
    pub cache_write_tokens: i64,
    /// Cumulative cache-read tokens.
    pub cache_read_tokens: i64,
    /// Latest observed event timestamp in Unix epoch ms.
    pub observed_at_ms: i64,
}

/// Request body of `POST /node/v1/usage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeUsagePush {
    /// Protocol version (must equal `1`).
    pub v: u64,
    /// Node cell identifier.
    pub cell_id: String,
    /// Hourly usage buckets (`<= 256`).
    pub buckets: Vec<NodeUsageBucket>,
}

/// Signed control-plane response to `POST /node/v1/usage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeUsageAnswer {
    /// Protocol version (`1`).
    pub v: u64,
    /// Server timestamp in Unix epoch ms.
    pub server_time_ms: u64,
    /// Accepted bucket rows upserted.
    pub accepted: u64,
    /// Skipped invalid or out-of-window rows.
    pub skipped: u64,
}

impl NodeUsagePush {
    /// Validate a slice of hourly usage buckets without checking envelope fields.
    pub fn validate_buckets(buckets: &[NodeUsageBucket]) -> Result<(), Error> {
        crate::ensure_body(buckets.len() <= MAX_USAGE_BUCKETS, "usage")?;
        for b in buckets {
            let ok_src = matches!(
                b.source.as_str(),
                "claude" | "codex" | "agy" | "t3" | "astergate"
            );
            let ok_model = !b.model.trim().is_empty()
                && b.model.len() <= 160
                && !b.model.bytes().any(|c| c < 0x20 || c == 0x7f);
            let ok_counts = b.messages >= 0
                && b.input_tokens >= 0
                && b.output_tokens >= 0
                && b.cache_write_tokens >= 0
                && b.cache_read_tokens >= 0;
            crate::ensure_body(
                ok_src
                    && ok_model
                    && b.bucket_ms > 0
                    && b.bucket_ms % HOUR_MS == 0
                    && ok_counts
                    && b.observed_at_ms > 0,
                "usage.buckets",
            )?;
        }
        Ok(())
    }

    /// Strictly parse and validate a `POST /node/v1/usage` body.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > Limit::AgentEvents.bytes() {
            return Err(Error::TooLarge {
                limit: Limit::AgentEvents,
                size: bytes.len(),
            });
        }
        let push: Self = json::parse(bytes)?;
        crate::ensure_body(
            push.v == 1 && !push.cell_id.is_empty() && push.cell_id.len() <= 64,
            "usage",
        )?;
        Self::validate_buckets(&push.buckets)?;
        Ok(push)
    }
}
