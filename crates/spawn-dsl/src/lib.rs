//! Declarative domain-specific languages for Spawn (`#387`, Wave 4 Track 4A):
//!
//! - [`fold`] (`FoldSpec`): single-source event protocol, fold state machine,
//!   and §14 causal-invariant specification compiling to PostgreSQL SQL, Rust
//!   ADTs + reducers, and TypeScript types + validators.
//! - [`gate_spec`] (`GateSpec`): declarative black-box scenario language
//!   compiling to structured IR and portable POSIX `sh` scenario scripts.
//! - [`pipeline`] (`.pipeline`): Dynamic Gate Pipeline DSL with composable
//!   policy combinators, static trust-floor/DAG checks, and the shared
//!   `GatePipelineIr` JSON v1 contract for `spawn-gate` pipeline planning.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod fold;
pub mod gate_spec;
pub mod pipeline;
pub mod span;

pub use span::{DslError, Span};
