//! Unified sandbox profiles, isolation policies, cgroups v2 resource limits,
//! and pluggable execution backends (`bwrap` and microVM) for Spawn (`#388`).
//!
//! Pure configuration, validation, and plan generation with zero `unsafe`,
//! zero networking sockets, and zero direct environment lookups.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod backend;
pub mod bwrap;
pub mod isolation;
pub mod limits;
pub mod microvm;
pub mod profile;

pub use backend::{ExecutionPlan, SandboxBackend, SandboxError};
pub use bwrap::{BwrapBackend, emit_mount_args};
pub use isolation::{
    IsolationPolicy, LandlockPolicy, LandlockRule, NetworkPolicy, SeccompProfile, SocketMaskPolicy,
    UserNamespacePolicy,
};
pub use limits::{CgroupV2Plan, ResourceLimits};
pub use microvm::{MicroVmBackend, MicroVmConfig, RootfsMode, VmHypervisor};
pub use profile::{EnvPolicy, MountSpec, SandboxKind, SandboxProfile};
