//! Spawn domain: types, ports, event normalization, Agent Bridge and
//! Observer logic. The domain modules are IO-free; `server_error` is the
//! one best-effort local JSONL spool for redacted server HTTP errors and
//! caught panics shared by `spawn serve` and `spawn-node-gateway`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

// `bridge.rs` carries 5 pre-existing private intra-doc links and is locked by
// concurrent PRs (#126/#150); clean up inside `bridge.rs` after those merge.
pub mod admission;
pub mod agent_events;
pub mod agent_queue;
pub mod authority;
pub mod automation;
#[allow(rustdoc::private_intra_doc_links)]
pub mod bridge;
pub mod command;
#[cfg(feature = "testing")]
pub mod contract;
pub mod control;
pub mod coord;
pub mod cost_reconcile;
pub mod driver;
pub mod driver_codex;
pub mod driver_gemini;
pub mod event;
pub mod feature_coverage;
pub mod feature_deps;
pub mod follow_up;
pub mod grading;
pub mod id;
pub mod ingest;
pub mod mask;
#[cfg(feature = "testing")]
pub mod memory;
pub mod message;
pub mod mission;
pub mod node_proto;
pub mod observation;
pub mod observe;
pub mod path_role;
pub mod port;
pub mod redact;
pub mod screen;
pub mod server_error;
pub mod shell;
pub mod task_recovery;
pub mod time;
pub mod transcripts;
pub mod tui;
