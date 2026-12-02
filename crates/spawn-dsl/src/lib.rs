//! Declarative domain-specific languages for Spawn (`#387`):
//!
//! - [`fold`] (`FoldSpec`): single-source event protocol, fold state machine,
//!   and §14 causal-invariant specification compiling to PostgreSQL SQL, Rust
//!   ADTs + reducers, and TypeScript types + validators.
//! - [`gate_spec`] (`GateSpec`): declarative black-box scenario language
//!   compiling to structured IR and portable POSIX `sh` scenario scripts.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod fold;
pub mod gate_spec;
pub mod span;

pub use span::{DslError, Span};
