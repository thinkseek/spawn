//! Black-box contract matrix for `engine_view` (`BwrapView` + `ContainerView`),
//! extra mounts, gitconfig secret detection, and worker isolation.

#![allow(clippy::disallowed_methods)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use spawn_core::port::{EngineView, ViewedLaunch};
use spawn_host::engine_view::{
    AgyDataDir, EnginePaths, EngineViews, HOST_DIRECTORIES, gitconfig_has_no_inline_secrets,
    parse_extra_mounts,
};
use spawn_host::{
    BwrapView, ContainerView, ExtraMount, HomeIsolation, HostInheritMode, Scratch, ViewConfig,
};

fn required() -> bool {
    std::env::var("SPAWN_REQUIRE_HERDR").is_ok_and(|v| v == "1")
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

struct Fixture {
    scratch: Scratch,
    private_scratch: Scratch,
}

impl Fixture {
    fn new() -> Self {
        let parent = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        std::fs::create_dir_all(&parent).unwrap();
        let scratch = Scratch::new_in(&parent, "ev");
        let private_scratch = Scratch::new_in(&std::env::temp_dir(), "ev-priv");
        for p in [scratch.path(), private_scratch.path()] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let f = Self {
            scratch,
            private_scratch,
        };
        std::fs::create_dir_all(f.runtime()).unwrap();
        std::fs::set_permissions(f.runtime(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir_all(f.workspace()).unwrap();
        for dir in [
            ".ssh",
            ".claude",
            ".gemini",
            ".codex",
            ".config/gh",
            ".config/spawn",
        ] {
            write(&f.home().join(dir).join("canary"), "secret");
        }
        write(&f.home().join(".pgpass"), "secret");
        write(&f.home().join(".gemini/antigravity-cli/brain/old"), "mine");
        write(&f.keep().join("api-key"), "secret");
        f
    }
    fn home(&self) -> PathBuf {
        self.scratch.join("home")
    }
    fn runtime(&self) -> PathBuf {
        self.scratch.join("run")
    }
    fn keep(&self) -> PathBuf {
        self.scratch.join("keep")
    }
    fn workspace(&self) -> PathBuf {
        self.scratch.join("ws")
    }
    fn engine_home(&self) -> PathBuf {
        self.home().join(".gemini/antigravity-cli")
    }
    fn private(&self) -> PathBuf {
        self.private_scratch.path().join("ev-priv-dir")
    }

    fn config(&self, iso: HomeIsolation) -> ViewConfig {
        let mut host_directories: Vec<PathBuf> =
            HOST_DIRECTORIES.iter().map(PathBuf::from).collect();
        host_directories.push(self.keep());
        host_directories.push(self.private_scratch.path().to_path_buf());
        ViewConfig {
            home: self.home(),
            xdg_config_home: Some(self.home().join("cfg")),
            xdg_state_home: Some(self.home().join("state")),
            runtime_dir: self.runtime(),
            host_directories,
            loop_dirs: vec![],
            extra_files: vec![],
            host_tmpdir: Some(self.scratch.join("vartmp")),
            private_dir: self.private(),
            canonical_workspace: None,
            home_isolation: iso,
            extra_mounts: vec![],
            inherit_host: HostInheritMode::Off,
            inherit_host_paths: vec![],
            engines: EngineViews::default(),
            path_env: std::env::var("PATH").ok(),
            container_env: std::env::var("container").ok(),
        }
    }
}

fn run_in(words: &[String], script: &str) -> std::process::Output {
    Command::new(&words[0])
        .args(&words[1..])
        .args(["/bin/sh", "-c", script])
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn bwrap_masks_whitelist_extra_mounts_and_agy_isolation_contract() {
    let f = Fixture::new();
    let view = match BwrapView::new("bwrap", f.config(HomeIsolation::Blacklist)) {
        Ok(v) => v,
        Err(why) => {
            assert!(!required(), "SPAWN_REQUIRE_HERDR=1 and no bwrap: {why}");
            return;
        }
    };

    let ws_s = f.workspace().display().to_string();
    let eh_s = f.engine_home().display().to_string();
    let launch = ViewedLaunch {
        engine: "agy",
        workspace: &ws_s,
        engine_home: &eh_s,
        worker_id: Some("w1"),
        exit_file: None,
    };
    let words = view.wrap(&launch).unwrap();
    let out = run_in(
        &words,
        &format!(
            "test -z \"$(cat '{}/.pgpass' 2>/dev/null)\" && test ! -e '{}/.ssh/canary' && test ! -e '{}/api-key' && echo ok > '{}/w.txt' && echo ok",
            f.home().display(),
            f.home().display(),
            f.keep().display(),
            f.workspace().display()
        ),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(f.workspace().join("w.txt").is_file());

    let ssh_s = f.home().join(".ssh").display().to_string();
    assert!(
        view.wrap(&ViewedLaunch {
            workspace: &ssh_s,
            ..launch
        })
        .is_err()
    );

    let readonly_dir = f.scratch.join("ro-data");
    let writable_dir = f.scratch.join("rw-data");
    write(&readonly_dir.join("f"), "ro");
    write(&writable_dir.join("f"), "rw");
    let mut wl = f.config(HomeIsolation::Whitelist);
    wl.extra_mounts = vec![
        ExtraMount {
            path: readonly_dir.clone(),
            writable: false,
        },
        ExtraMount {
            path: writable_dir.clone(),
            writable: true,
        },
    ];
    let wl_words = BwrapView::new("bwrap", wl).unwrap().wrap(&launch).unwrap();
    let out2 = run_in(
        &wl_words,
        &format!(
            "test ! -e '{}/.pgpass' && cat '{}/f' >/dev/null && ! touch '{}/nope' 2>/dev/null && echo hi > '{}/ok'",
            f.home().display(),
            readonly_dir.display(),
            readonly_dir.display(),
            writable_dir.display()
        ),
    );
    assert!(
        out2.status.success(),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );

    let agy = AgyDataDir::per_worker(f.scratch.join("agy-data"));
    assert!(agy.root.ends_with("agy-data"));
    assert!(EnginePaths::<AgyDataDir>::from_parts(None, Some(agy)).is_some());
}

#[test]
fn container_view_env_parsing_and_gitconfig_secret_contract() {
    let f = Fixture::new();
    let mut cfg = f.config(HomeIsolation::Blacklist);
    cfg.container_env = None;
    let bare = spawn_host::ContainerEnv {
        in_container: false,
        runtime: None,
        signals: vec![],
    };
    let docker = spawn_host::ContainerEnv {
        in_container: true,
        runtime: Some("docker".into()),
        signals: vec!["/.dockerenv".into()],
    };
    assert!(ContainerView::new_with_detector(cfg.clone(), &|| bare.clone()).is_err());
    let cv = ContainerView::new_with_detector(cfg, &|| docker.clone()).unwrap();
    let ws_s = f.workspace().display().to_string();
    let eh_s = f.engine_home().display().to_string();
    let words = cv
        .wrap(&ViewedLaunch {
            engine: "agy",
            workspace: &ws_s,
            engine_home: &eh_s,
            worker_id: Some("w1"),
            exit_file: None,
        })
        .unwrap();
    assert!(words.iter().any(|w| w.starts_with("TMPDIR=")));

    let mounts = parse_extra_mounts("/opt/ro:ro,/opt/rw:rw");
    assert_eq!(mounts.len(), 2);
    assert!(!mounts[0].writable && mounts[1].writable);
    assert!(parse_extra_mounts(" , ").is_empty());

    assert!(gitconfig_has_no_inline_secrets("[user]\n  name = Alice\n"));
    assert!(!gitconfig_has_no_inline_secrets(
        "[url \"https://user:ghp_secret@github.com/\"]\n  insteadOf = https://github.com/\n"
    ));
}
