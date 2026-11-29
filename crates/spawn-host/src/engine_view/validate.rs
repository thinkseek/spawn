//! The invariants of a [`ViewConfig`], checked before any view is made.

use std::path::Path;

use super::config::ViewConfig;
use super::paths::{paths_overlap, prospective_canonical, validate_abs_clean};
use super::policy::HomeIsolation;

fn validate_managed_root(
    root: &Path,
    label: &str,
    config: &ViewConfig,
    private_norm: &Path,
    home_norm: &Path,
) -> Result<(), String> {
    validate_abs_clean(root, label)?;
    let root_norm = prospective_canonical(root).unwrap_or_else(|_| root.to_path_buf());
    if root_norm == Path::new("/") {
        return Err(format!("{label} cannot resolve to /"));
    }
    if paths_overlap(root, &config.private_dir) || paths_overlap(&root_norm, private_norm) {
        return Err(format!(
            "{label} {} overlaps the view's private directory {}",
            root.display(),
            config.private_dir.display()
        ));
    }
    if config.home_isolation == HomeIsolation::Whitelist
        && (paths_overlap(root, &config.home) || paths_overlap(&root_norm, home_norm))
    {
        return Err(format!(
            "{label} {} overlaps $HOME {} in whitelist mode",
            root.display(),
            config.home.display()
        ));
    }
    Ok(())
}

pub(super) fn validate_config_for(config: &ViewConfig) -> Result<(), String> {
    let home_norm = prospective_canonical(&config.home).unwrap_or_else(|_| config.home.clone());
    let private_norm =
        prospective_canonical(&config.private_dir).unwrap_or_else(|_| config.private_dir.clone());
    if config.home_isolation == HomeIsolation::Whitelist
        && (config.home == Path::new("/") || home_norm == Path::new("/"))
    {
        return Err("HOME cannot be / in whitelist mode".to_string());
    }
    if let Some(target) = &config.canonical_workspace {
        validate_abs_clean(target, "canonical workspace")?;
        let target_norm = prospective_canonical(target).unwrap_or_else(|_| target.clone());
        if target_norm == Path::new("/") {
            return Err("canonical workspace cannot resolve to /".to_string());
        }
        for (other, label) in [
            (config.home.as_path(), "$HOME"),
            (home_norm.as_path(), "$HOME"),
            (Path::new("/run"), "/run"),
            (Path::new("/tmp"), "/tmp"),
            (config.private_dir.as_path(), "the view's private directory"),
            (private_norm.as_path(), "the view's private directory"),
            (config.runtime_dir.as_path(), "XDG_RUNTIME_DIR"),
        ] {
            if paths_overlap(target, other) || paths_overlap(&target_norm, other) {
                return Err(format!(
                    "canonical workspace {} overlaps {label} ({})",
                    target.display(),
                    other.display()
                ));
            }
        }
    }
    for (engine, root) in config.engines.data_dirs() {
        validate_managed_root(
            root,
            engine.data_dir_env_var(),
            config,
            &private_norm,
            &home_norm,
        )?;
    }
    for mount in &config.extra_mounts {
        validate_managed_root(
            &mount.path,
            "extra mount",
            config,
            &private_norm,
            &home_norm,
        )?;
    }
    for inherit_path in &config.inherit_host_paths {
        validate_abs_clean(inherit_path, "SPAWN_SANDBOX_INHERIT_HOST_PATHS entry")?;
        let norm = prospective_canonical(inherit_path).unwrap_or_else(|_| inherit_path.clone());
        if norm == Path::new("/") {
            return Err(format!(
                "SPAWN_SANDBOX_INHERIT_HOST_PATHS entry {} cannot resolve to /",
                inherit_path.display()
            ));
        }
        if paths_overlap(inherit_path, &config.private_dir) || paths_overlap(&norm, &private_norm) {
            return Err(format!(
                "SPAWN_SANDBOX_INHERIT_HOST_PATHS entry {} overlaps the view's private directory {}",
                inherit_path.display(),
                config.private_dir.display()
            ));
        }
        if inherit_path == &config.home
            || norm == home_norm
            || config.home.starts_with(inherit_path)
            || home_norm.starts_with(&norm)
        {
            return Err(format!(
                "SPAWN_SANDBOX_INHERIT_HOST_PATHS entry {} holds or equals $HOME {}",
                inherit_path.display(),
                config.home.display()
            ));
        }
    }
    Ok(())
}
