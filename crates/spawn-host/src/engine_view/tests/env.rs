#![cfg(test)]

use super::{AgyBrain, AgyDataDir, AgyWorkerHome, ViewConfig, ViewEngine, lookup};
use std::path::{Path, PathBuf};

#[test]
fn the_config_reads_the_users_home_runtime_and_herdr_directories() {
    let config = ViewConfig::from_env(&lookup(&[
        ("HOME", "/home/u"),
        ("XDG_RUNTIME_DIR", "/run/user/7"),
        ("XDG_CONFIG_HOME", "/home/u/cfg"),
        ("XDG_STATE_HOME", "/home/u/st"),
        ("TMPDIR", "/var/tmp/spawn"),
    ]));
    assert_eq!(config.home, PathBuf::from("/home/u"));
    assert_eq!(config.runtime_dir, PathBuf::from("/run/user/7"));
    assert_eq!(config.host_tmpdir, Some(PathBuf::from("/var/tmp/spawn")));
    // The private directory is inside the masked runtime directory,
    // never in the shared TMPDIR.
    assert_eq!(
        config.private_dir,
        PathBuf::from(format!(
            "/run/user/7/spawn-engine-view-{}",
            crate::current_uid()
        ))
    );
    assert_eq!(
        config.loop_dirs,
        vec![PathBuf::from("/home/u/.local/share/spawn-rsi")]
    );
    let dirs = config.directory_targets();
    for want in [
        "/run/keep",
        "/run/keep-test",
        "/tmp",
        "/run/user/7",
        "/home/u/.config/herdr",
        "/home/u/.config/herdr-core",
        "/home/u/.local/state/herdr-core",
        "/home/u/cfg/herdr",
        "/home/u/cfg/herdr-core",
        "/home/u/st/herdr-core",
        "/home/u/.claude",
        "/home/u/.gemini",
        "/home/u/.config/antigravity",
        "/home/u/.codex",
        "/home/u/.hermes",
        "/home/u/.ssh",
        "/home/u/.gnupg",
        "/home/u/.config/gh",
        "/home/u/.aws",
        "/home/u/.config/anthropic",
        "/home/u/.config/spawn",
        "/home/u/.config/cloudflare",
        "/home/u/.config/observe3-private",
        // $XDG_CONFIG_HOME's own, too.
        "/home/u/cfg/antigravity",
        "/home/u/cfg/gh",
        "/home/u/cfg/anthropic",
        "/home/u/cfg/spawn",
        "/home/u/cfg/cloudflare",
        "/home/u/cfg/observe3-private",
        // The loop's shared TMPDIR is masked, never bound.
        "/var/tmp/spawn",
    ] {
        assert!(dirs.contains(&PathBuf::from(want)), "{want}: {dirs:?}");
    }
    let files = config.file_targets();
    for want in [
        "/home/u/.local/share/spawn-rsi/spawn.env",
        "/home/u/.claude.json",
        "/home/u/.pgpass",
        "/home/u/.netrc",
        "/home/u/.git-credentials",
    ] {
        assert!(files.contains(&PathBuf::from(want)), "{want}: {files:?}");
    }
}

#[test]
fn without_a_runtime_directory_the_users_default_one_is_masked() {
    let config = ViewConfig::from_env(&lookup(&[("HOME", "/home/u")]));
    assert_eq!(
        config.runtime_dir,
        PathBuf::from(format!("/run/user/{}", crate::current_uid()))
    );
    assert_eq!(config.xdg_config_home, None);
    assert_eq!(config.canonical_workspace, None);
    assert_eq!(config.home_isolation, super::HomeIsolation::Blacklist);
    assert!(config.extra_mounts.is_empty());
    assert_eq!(config.engines.data_dir(ViewEngine::Agy), None);
    assert!(!config.engines.isolates_workers(ViewEngine::Agy));
    assert!(!config.engines.isolates_agy_brain());
}

#[test]
fn parse_extra_mounts_handles_ro_rw_and_default() {
    use super::{ExtraMount, parse_extra_mounts};
    assert_eq!(
        parse_extra_mounts(" /opt/tools:ro , /data/cache/:rw , /var/lib/ref:/var/lib/two "),
        vec![
            ExtraMount {
                path: PathBuf::from("/opt/tools"),
                writable: false,
            },
            ExtraMount {
                path: PathBuf::from("/data/cache"),
                writable: true,
            },
            ExtraMount {
                path: PathBuf::from("/var/lib/ref"),
                writable: true,
            },
            ExtraMount {
                path: PathBuf::from("/var/lib/two"),
                writable: true,
            },
        ]
    );
    assert!(parse_extra_mounts(" , ").is_empty());
}

#[test]
fn from_env_reads_canonical_workspace_whitelist_extra_mounts_and_agy_data_dir() {
    let enabled = ViewConfig::from_env(&lookup(&[
        ("HOME", "/home/u"),
        ("SPAWN_SANDBOX_CANONICAL_WORKSPACE", "/workspace/"),
        ("SPAWN_SANDBOX_HOME_ISOLATION", "whitelist"),
        ("SPAWN_ENGINE_VIEW_WRITABLE", "/opt/a:ro,/opt/b"),
        ("SPAWN_AGY_DATA_DIR", "/data01/agy/"),
    ]));
    assert_eq!(
        enabled.canonical_workspace,
        Some(PathBuf::from("/workspace"))
    );
    assert_eq!(enabled.home_isolation, super::HomeIsolation::Whitelist);
    assert_eq!(enabled.extra_mounts.len(), 2);
    assert!(!enabled.extra_mounts[0].writable);
    assert!(enabled.extra_mounts[1].writable);
    assert_eq!(
        enabled.engines.data_dir(ViewEngine::Agy),
        Some(Path::new("/data01/agy"))
    );
    assert!(enabled.engines.isolates_workers(ViewEngine::Agy));
    assert!(!enabled.engines.isolates_agy_brain());

    let isolated_brain = ViewConfig::from_env(&lookup(&[
        ("HOME", "/home/u"),
        ("SPAWN_AGY_DATA_DIR", "/data01/agy"),
        ("SPAWN_AGY_ISOLATE_BRAIN", "1"),
    ]));
    assert!(isolated_brain.engines.isolates_workers(ViewEngine::Agy));
    assert!(isolated_brain.engines.isolates_agy_brain());

    let disabled = ViewConfig::from_env(&lookup(&[
        ("HOME", "/home/u"),
        ("SPAWN_SANDBOX_CANONICAL_WORKSPACE", "OFF"),
        ("SPAWN_AGY_DATA_DIR", "/data01/agy"),
        ("SPAWN_AGY_ISOLATE_WORKERS", "0"),
        ("SPAWN_AGY_ISOLATE_BRAIN", "0"),
    ]));
    assert_eq!(disabled.canonical_workspace, None);
    assert!(!disabled.engines.isolates_workers(ViewEngine::Agy));
    assert!(!disabled.engines.isolates_agy_brain());
    assert_eq!(
        disabled.engines.agy_data(),
        Some(&AgyDataDir {
            root: PathBuf::from("/data01/agy"),
            home: AgyWorkerHome::Host,
            brain: AgyBrain::Shared,
        })
    );
}
