//! spawn-node v1's gateway (design §2, docs/node-protocol-v1.md): the only
//! door between a node and the ledger. It checks every request's shape,
//! pace, clock and Ed25519 signature, calls one of the four
//! `spawn_node_gw_*` functions as the restricted `spawn_node_gateway`
//! login (verify-then-commit), streams results to disk, serves artifacts,
//! and signs everything it answers with the primary's key.
//!
//! Synchronous throughout: a std-only HTTP/1.1 server ([`http`]) with a
//! fixed pool of worker threads sharing a bounded PostgreSQL connection
//! pool ([`dbpool::PgPool`]); a worker borrows a connection only for one
//! ledger call. No async runtime, no unsafe code.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// The loopback admin bridge: artifacts written and results read back by
/// an integrator on another host.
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
