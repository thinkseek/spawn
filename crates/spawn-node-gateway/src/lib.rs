//! Synchronous `spawn-node` v1 gateway: request verification, Ed25519 signing,
//! PostgreSQL ledger calls, result spooling, artifact streaming, and terminal bridge.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Loopback admin bridge for artifacts, results, and terminal relays.
pub mod admin;
/// Content-addressed artifact verification and disk streaming.
pub mod artifacts;
/// In-memory node public-key cache with TTL and capacity eviction.
pub mod cache;
/// Cross-host D6 CAS incremental sync and checkpoint handlers.
pub mod cas_sync;
pub use cas_sync::StagingLimits;
/// Bounded shared PostgreSQL connection pool for the worker threads.
pub mod dbpool;
pub use dbpool::DEFAULT_DB_POOL;
/// Environment and CLI configuration parsing.
pub mod config;
/// Request validation, signature checks, and PostgreSQL gateway handlers.
pub mod gateway;
/// Synchronous HTTP/1.1 listener and connection loop.
pub mod http;
/// Request byte/rate limits and per-node concurrency guards.
pub mod limits;
/// Primary Ed25519 signing key loading and creation.
pub mod primary;
mod raw_sessions;
/// SIGHUP reload of the pacing allowances (Layer 1); anything else refused.
pub mod reload;
/// Result log and metadata storage helpers.
pub mod results;
/// Opt-in S3/R2/COS SigV4 artifact offload and presigned URL generation.
pub mod s3_offload;
/// Bounded span/size parsing helpers.
pub mod span;
/// Persistent node WebSocket bridge and loopback admin terminal relay.
pub mod terminal_bridge;

pub use config::Config;
pub use gateway::{
    Clock, Connector, Gateway, ResultAnswer, Rid, Settings, SpecAnswer, spawn, spawn_with,
    system_clock,
};
pub use spawn_node_proto::agent_events::NodeAgentEventsAnswer;

pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
