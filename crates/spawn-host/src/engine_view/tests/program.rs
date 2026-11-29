#![cfg(test)]

use super::{BwrapView, EnginePaths, EngineViews, ViewConfig};
use spawn_core::port::ViewedLaunch;
use std::path::{Path, PathBuf};

#[test]
fn collect_program_ro_binds_resolves_symlink_chain_under_symlinked_home() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = crate::Scratch::new("spawn-view-symlink-home");
    let real_home = scratch.join("real-home");
    let link_home = scratch.join("link-home");
    let ws = scratch.join("ws");
    let runtime = scratch.join("run");
    let claude_home = real_home.join(".claude");
    let real_bin = link_home.join(".local/opt/node/lib/claude.exe");
    let link_bin = link_home.join(".local/opt/node/bin/claude");
    let entry_bin = scratch.join("bin/claude");
    for dir in [&claude_home, &ws, &runtime, entry_bin.parent().unwrap()] {
        std::fs::create_dir_all(dir).expect("mkdir");
    }
    std::os::unix::fs::symlink(&real_home, &link_home).expect("home symlink");
    std::fs::create_dir_all(real_bin.parent().unwrap()).expect("real bin parent");
    std::fs::create_dir_all(link_bin.parent().unwrap()).expect("link bin parent");
    std::fs::write(&real_bin, "#!/bin/sh\necho ok\n").expect("write real");
    std::fs::set_permissions(&real_bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::os::unix::fs::symlink("../lib/claude.exe", &link_bin).expect("sym1");
    std::os::unix::fs::symlink(&link_bin, &entry_bin).expect("sym2");

    let cfg = ViewConfig {
        home: link_home,
        xdg_config_home: None,
        xdg_state_home: None,
        runtime_dir: runtime.clone(),
        host_directories: Vec::new(),
        loop_dirs: Vec::new(),
        extra_files: Vec::new(),
        host_tmpdir: None,
        private_dir: runtime.join("spawn-engine-view-test"),
        canonical_workspace: Some(PathBuf::from("/workspace")),
        home_isolation: super::HomeIsolation::Whitelist,
        extra_mounts: Vec::new(),
        inherit_host: super::HostInheritMode::Off,
        inherit_host_paths: Vec::new(),
        engines: EngineViews {
            claude: Some(EnginePaths::Program(entry_bin)),
            ..EngineViews::default()
        },
        path_env: None,
        container_env: None,
    };
    let view = BwrapView {
        program: PathBuf::from("/usr/bin/bwrap"),
        config: cfg,
    };
    let planned = view
        .plan(&ViewedLaunch {
            engine: "claude",
            workspace: &ws.display().to_string(),
            engine_home: &claude_home.display().to_string(),
            worker_id: Some("w-sym"),
            exit_file: None,
        })
        .expect("plan through symlinked $HOME");

    let canon_real = std::fs::canonicalize(&real_bin)
        .unwrap()
        .display()
        .to_string();
    let expected_link = std::fs::canonicalize(real_home.join(".local/opt/node/bin"))
        .unwrap()
        .join("claude")
        .display()
        .to_string();
    assert!(
        planned
            .words
            .windows(3)
            .any(|w| w == ["--ro-bind", canon_real.as_str(), expected_link.as_str()]),
        "expected symlink hop inside symlinked $HOME to resolve canonical parent bind: {:?}",
        planned.words
    );
}

fn prog_mask_view(
    home: &Path,
    runtime: &Path,
    host_keep: &Path,
    private_dir: &Path,
    link_bin: &Path,
) -> BwrapView {
    BwrapView {
        program: PathBuf::from("/usr/bin/bwrap"),
        config: ViewConfig {
            home: home.to_path_buf(),
            xdg_config_home: None,
            xdg_state_home: None,
            runtime_dir: runtime.to_path_buf(),
            host_directories: vec![host_keep.to_path_buf()],
            loop_dirs: Vec::new(),
            extra_files: Vec::new(),
            host_tmpdir: None,
            private_dir: private_dir.to_path_buf(),
            canonical_workspace: Some(PathBuf::from("/workspace")),
            home_isolation: super::HomeIsolation::Whitelist,
            extra_mounts: Vec::new(),
            inherit_host: super::HostInheritMode::Off,
            inherit_host_paths: Vec::new(),
            engines: EngineViews {
                claude: Some(EnginePaths::Program(link_bin.to_path_buf())),
                ..EngineViews::default()
            },
            path_env: None,
            container_env: None,
        },
    }
}

#[test]
fn whitelist_refuses_program_symlink_targeting_masked_or_private_file_for_plain_and_symlinked_home()
{
    use std::os::unix::fs::PermissionsExt;
    for symlinked_home in [false, true] {
        let scratch = crate::Scratch::new("spawn-view-prog-mask-guard");
        let real_home = scratch.join("real-home");
        let home = if symlinked_home {
            let link = scratch.join("link-home");
            std::fs::create_dir_all(&real_home).expect("real home");
            std::os::unix::fs::symlink(&real_home, &link).expect("link home");
            link
        } else {
            real_home.clone()
        };
        let ws = scratch.join("ws");
        let runtime = scratch.join("run");
        let private_dir = runtime.join("spawn-engine-view-test");
        let host_keep = scratch.join("keep");
        let claude_home = real_home.join(".claude");
        let ssh_dir = real_home.join(".ssh");
        let bin_dir = home.join(".local/bin");
        for dir in [
            &ws,
            &runtime,
            &private_dir,
            &host_keep,
            &claude_home,
            &ssh_dir,
            &bin_dir,
        ] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        std::fs::set_permissions(&private_dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod private");
        let ssh_exec = ssh_dir.join("exec-secret");
        let priv_exec = private_dir.join("priv-exec");
        let keep_exec = host_keep.join("keep-exec");
        for secret in [&ssh_exec, &priv_exec, &keep_exec] {
            std::fs::write(secret, "#!/bin/sh\necho LEAK\n").expect("write secret exec");
            std::fs::set_permissions(secret, std::fs::Permissions::from_mode(0o755))
                .expect("chmod secret exec");
        }

        let link_bin = bin_dir.join("claude");
        for (case_name, target) in [
            ("ssh", &ssh_exec),
            ("private", &priv_exec),
            ("host_keep", &keep_exec),
        ] {
            let _ = std::fs::remove_file(&link_bin);
            std::os::unix::fs::symlink(target, &link_bin).expect("symlink prog");

            let view = prog_mask_view(&home, &runtime, &host_keep, &private_dir, &link_bin);
            let planned = view
                .plan(&ViewedLaunch {
                    engine: "claude",
                    workspace: &ws.display().to_string(),
                    engine_home: &claude_home.display().to_string(),
                    worker_id: Some("w-guard"),
                    exit_file: None,
                })
                .expect("plan");

            let canon_target = std::fs::canonicalize(target).unwrap().display().to_string();
            let canon_link = std::fs::canonicalize(bin_dir.as_path())
                .unwrap()
                .join("claude")
                .display()
                .to_string();
            let link_str = link_bin.display().to_string();
            assert!(
                !planned.words.windows(3).any(|w| {
                    w[0] == "--ro-bind"
                        && (w[1] == canon_target
                            || w[2] == canon_target
                            || w[2] == canon_link
                            || w[2] == link_str)
                }),
                "symlinked_home={symlinked_home} case={case_name}: unexpected program ro-bind in {:?}",
                planned.words
            );
        }
    }
}
