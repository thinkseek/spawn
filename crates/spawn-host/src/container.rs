//! Container runtime detection and `bwrap` capability probing.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::path::Path;

use crate::engine_view::{BwrapView, ViewConfig};

/// Result of inspecting whether the current process runs inside a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerEnv {
    /// `true` when at least one container runtime signal was observed.
    pub in_container: bool,
    /// Best-effort container runtime name (`"docker"`, `"podman"`, `"kubernetes"`, etc.).
    pub runtime: Option<String>,
    /// Evidence signals found during inspection.
    pub signals: Vec<String>,
}

/// Result of probing whether `bwrap` can create a sandboxed filesystem view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BwrapCapability {
    /// `bwrap` works cleanly (`BwrapView::new` self-check passed).
    Ready,
    /// Running inside a container that blocks nested user/mount namespaces.
    BlockedInContainer(String),
    /// Unavailable for non-container reasons.
    Unavailable(String),
}

/// Detect whether the current process runs inside a container using root markers, cgroup, and `container` env hint.
#[must_use]
pub fn detect_container(container_env: Option<&str>) -> ContainerEnv {
    let root = Path::new("/");
    let mut signals = Vec::new();
    let mut runtime: Option<String> = None;

    for (rel, tag, rt) in [
        (".dockerenv", "/.dockerenv", "docker"),
        ("run/.containerenv", "/run/.containerenv", "podman"),
    ] {
        if root.join(rel).exists() {
            signals.push(tag.to_string());
            runtime.get_or_insert_with(|| rt.to_string());
        }
    }
    if let Ok(cgroup) = std::fs::read_to_string(root.join("proc/1/cgroup")) {
        let lower = cgroup.to_ascii_lowercase();
        for (needle, name) in [
            ("docker", "docker"),
            ("containerd", "containerd"),
            ("kubepods", "kubernetes"),
            ("libpod", "podman"),
            ("lxc", "lxc"),
        ] {
            if lower.contains(needle) {
                let tag = format!("proc/1/cgroup:{needle}");
                if !signals.contains(&tag) {
                    signals.push(tag);
                }
                runtime.get_or_insert_with(|| name.to_string());
            }
        }
    }
    if let Some(trimmed) = container_env.map(str::trim).filter(|s| !s.is_empty()) {
        signals.push(format!("env:container={trimmed}"));
        runtime.get_or_insert_with(|| trimmed.to_string());
    }

    ContainerEnv {
        in_container: !signals.is_empty(),
        runtime,
        signals,
    }
}

/// Whether `error` from `BwrapView::new` indicates nested namespaces are blocked by an outer container.
#[must_use]
pub fn is_container_namespace_block(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "operation not permitted",
        "eperm",
        "no permissions to create a new namespace",
        "no permissions to create new namespace",
        "setting up uid map",
        "writing to uid_map",
        "failed rtm_newaddr",
        "unprivileged_userns_clone",
        "permission denied",
        "creating new namespace failed",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Probe `bwrap` with `config` and classify container namespace blocks.
#[must_use]
pub fn probe_bwrap(program: &str, config: &ViewConfig) -> BwrapCapability {
    match BwrapView::new(program, config.clone()) {
        Ok(_) => BwrapCapability::Ready,
        Err(error) => {
            if detect_container(config.container_env.as_deref()).in_container
                && is_container_namespace_block(&error)
            {
                BwrapCapability::BlockedInContainer(error)
            } else {
                BwrapCapability::Unavailable(error)
            }
        }
    }
}
