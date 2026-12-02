//! The writable binds of the engine's home and `TMPDIR`, per engine data plan.

use std::ffi::OsString;
use std::path::Path;

use super::bwrap::BwrapView;
use super::contexts::{AgyDataPlan, ClaudeDataPlan, CodexDataPlan};
use super::engines::AgyWorkerHome;

/// Push one `--bind <path> <path>` pair with native OsString words.
fn bind_same(words: &mut Vec<OsString>, path: &Path) {
    let word = path.as_os_str().to_owned();
    words.extend([OsString::from("--bind"), word.clone(), word]);
}

/// Push one `--ro-bind <src> <dst>` pair with native OsString words.
fn ro_bind(words: &mut Vec<OsString>, src: &Path, dst: &Path) {
    words.extend([
        OsString::from("--ro-bind"),
        src.as_os_str().to_owned(),
        dst.as_os_str().to_owned(),
    ]);
}

/// Push one `--tmpfs <dst>` word with native OsString.
fn tmpfs(words: &mut Vec<OsString>, dst: &Path) {
    words.extend([OsString::from("--tmpfs"), dst.as_os_str().to_owned()]);
}

/// Push one `--setenv <key> <value>` triple; the key is ASCII and the value
/// is a path carried as native bytes.
fn setenv_path(words: &mut Vec<OsString>, key: &str, value: &Path) {
    words.extend([
        OsString::from("--setenv"),
        OsString::from(key),
        value.as_os_str().to_owned(),
    ]);
}

impl BwrapView {
    pub(super) fn append_default_engine_binds<'a>(
        words: &mut Vec<OsString>,
        bound_dests: &mut Vec<&'a Path>,
        engine_home: &'a Path,
        tmpdir: &'a Path,
    ) {
        // The TMPDIR below the engine's home is already writable through
        // that bind: bound again, its path would be resolved anew when
        // `bwrap` runs, after a writer outside the view could swap it.
        for path in [engine_home, tmpdir] {
            if bound_dests.iter().any(|done| path.starts_with(done)) {
                continue;
            }
            bound_dests.push(path);
            bind_same(words, path);
        }
    }

    pub(super) fn append_agy_binds<'a>(
        words: &mut Vec<OsString>,
        bound_dests: &mut Vec<&'a Path>,
        engine_home: &'a Path,
        tmpdir: &'a Path,
        plan: &AgyDataPlan,
    ) {
        match plan.home {
            AgyWorkerHome::PerWorker => {
                bound_dests.push(engine_home);
                words.extend([
                    OsString::from("--bind"),
                    plan.worker_home.as_os_str().to_owned(),
                    engine_home.as_os_str().to_owned(),
                ]);
                for (src, rel) in &plan.overlays {
                    ro_bind(words, src, &engine_home.join(rel));
                }
                if let Some(shared_brain) = &plan.shared_brain {
                    words.extend([
                        OsString::from("--bind"),
                        shared_brain.as_os_str().to_owned(),
                        engine_home.join("brain").as_os_str().to_owned(),
                    ]);
                }
                bind_same(words, tmpdir);
                setenv_path(words, "XDG_CACHE_HOME", &engine_home.join("xdg-cache"));
            }
            AgyWorkerHome::Host => {
                Self::append_default_engine_binds(words, bound_dests, engine_home, tmpdir);
                let brain_src = plan
                    .shared_brain
                    .clone()
                    .unwrap_or_else(|| plan.worker_home.join("brain"));
                words.extend([
                    OsString::from("--bind"),
                    brain_src.as_os_str().to_owned(),
                    engine_home.join("brain").as_os_str().to_owned(),
                ]);
            }
        }
    }

    pub(super) fn append_claude_binds<'a>(
        words: &mut Vec<OsString>,
        bound_dests: &mut Vec<&'a Path>,
        home: &Path,
        engine_home: &'a Path,
        tmpdir: &Path,
        plan: &ClaudeDataPlan,
    ) {
        bound_dests.push(engine_home);
        words.extend([
            OsString::from("--bind"),
            plan.worker_home.as_os_str().to_owned(),
            engine_home.as_os_str().to_owned(),
        ]);
        for (src, rel, _is_dir) in &plan.ro_overlays {
            ro_bind(words, src, &engine_home.join(rel));
        }
        words.extend([
            OsString::from("--bind"),
            plan.host_projects.as_os_str().to_owned(),
            engine_home.join("projects").as_os_str().to_owned(),
        ]);
        tmpfs(words, &engine_home.join("cc-socks"));
        words.extend([
            OsString::from("--bind"),
            plan.claude_json.as_os_str().to_owned(),
            home.join(".claude.json").as_os_str().to_owned(),
            OsString::from("--bind"),
            plan.claude_json.as_os_str().to_owned(),
            engine_home.join(".claude.json").as_os_str().to_owned(),
        ]);
        bind_same(words, tmpdir);
        setenv_path(words, "CLAUDE_CONFIG_DIR", engine_home);
    }

    pub(super) fn append_codex_binds<'a>(
        words: &mut Vec<OsString>,
        bound_dests: &mut Vec<&'a Path>,
        engine_home: &'a Path,
        tmpdir: &Path,
        plan: &CodexDataPlan,
    ) {
        bound_dests.push(engine_home);
        words.extend([
            OsString::from("--bind"),
            plan.worker_home.as_os_str().to_owned(),
            engine_home.as_os_str().to_owned(),
        ]);
        for (src, rel, _is_dir) in &plan.ro_overlays {
            ro_bind(words, src, &engine_home.join(rel));
        }
        words.extend([
            OsString::from("--bind"),
            plan.host_sessions.as_os_str().to_owned(),
            engine_home.join("sessions").as_os_str().to_owned(),
        ]);
        bind_same(words, tmpdir);
        setenv_path(words, "CODEX_HOME", engine_home);
    }
}
