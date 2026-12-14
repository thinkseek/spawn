//! Filesystem view (`bwrap` / container fallback) isolating engines without deny rules:
//! `--ro-bind / / --dev /dev --proc /proc --die-with-parent --unshare-pid` (never `--new-session`
//! or `--unshare-net`), masking secrets/sockets first and binding workspace + engine home last.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod config;
mod container;
mod inherit;
mod plan;
mod sandbox_wire;

pub use config::{
    AgyBrain, AgyDataDir, AgyWorkerHome, EnginePaths, EngineViews, ExtraMount, HOST_DIRECTORIES,
    HomeIsolation, HostInheritMode, TMP_FALLBACK, ViewConfig, ViewEngine,
    gitconfig_has_no_inline_secrets, parse_extra_mounts,
};
pub use container::ContainerView;
pub use plan::{BwrapView, Mask, NativePlan, Plan};
