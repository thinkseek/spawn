//! The writable binds of the engine's home and `TMPDIR`, per engine data plan.

use std::path::Path;

use super::bwrap::BwrapView;
use super::contexts::{AgyDataPlan, ClaudeDataPlan, CodexDataPlan, GeminiDataPlan};
use super::engines::AgyWorkerHome;
use super::paths::path_word;

impl BwrapView {
    pub(super) fn append_default_engine_binds<'a>(
        words: &mut Vec<String>,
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
            words.extend(["--bind".to_string(), path_word(path), path_word(path)]);
        }
    }

    pub(super) fn append_agy_binds<'a>(
        words: &mut Vec<String>,
        bound_dests: &mut Vec<&'a Path>,
        engine_home: &'a Path,
        tmpdir: &'a Path,
        plan: &AgyDataPlan,
    ) {
        match plan.home {
            AgyWorkerHome::PerWorker => {
                bound_dests.push(engine_home);
                words.extend([
                    "--bind".to_string(),
                    path_word(&plan.worker_home),
                    path_word(engine_home),
                ]);
                for (src, rel) in &plan.overlays {
                    words.extend([
                        "--ro-bind".to_string(),
                        path_word(src),
                        path_word(&engine_home.join(rel)),
                    ]);
                }
                if let Some(shared_brain) = &plan.shared_brain {
                    words.extend([
                        "--bind".to_string(),
                        path_word(shared_brain),
                        path_word(&engine_home.join("brain")),
                    ]);
                }
                words.extend([
                    "--bind".to_string(),
                    path_word(tmpdir),
                    path_word(tmpdir),
                    "--setenv".to_string(),
                    "XDG_CACHE_HOME".to_string(),
                    path_word(&engine_home.join("xdg-cache")),
                ]);
            }
            AgyWorkerHome::Host => {
                Self::append_default_engine_binds(words, bound_dests, engine_home, tmpdir);
                let brain_src = plan
                    .shared_brain
                    .clone()
                    .unwrap_or_else(|| plan.worker_home.join("brain"));
                words.extend([
                    "--bind".to_string(),
                    path_word(&brain_src),
                    path_word(&engine_home.join("brain")),
                ]);
            }
        }
    }

    pub(super) fn append_claude_binds<'a>(
        words: &mut Vec<String>,
        bound_dests: &mut Vec<&'a Path>,
        home: &Path,
        engine_home: &'a Path,
        tmpdir: &Path,
        plan: &ClaudeDataPlan,
    ) {
        bound_dests.push(engine_home);
        words.extend([
            "--bind".to_string(),
            path_word(&plan.worker_home),
            path_word(engine_home),
        ]);
        for (src, rel, _is_dir) in &plan.ro_overlays {
            words.extend([
                "--ro-bind".to_string(),
                path_word(src),
                path_word(&engine_home.join(rel)),
            ]);
        }
        words.extend([
            "--bind".to_string(),
            path_word(&plan.host_projects),
            path_word(&engine_home.join("projects")),
            "--tmpfs".to_string(),
            path_word(&engine_home.join("cc-socks")),
            "--bind".to_string(),
            path_word(&plan.claude_json),
            path_word(&home.join(".claude.json")),
            "--bind".to_string(),
            path_word(&plan.claude_json),
            path_word(&engine_home.join(".claude.json")),
            "--bind".to_string(),
            path_word(tmpdir),
            path_word(tmpdir),
            "--setenv".to_string(),
            "CLAUDE_CONFIG_DIR".to_string(),
            path_word(engine_home),
        ]);
    }

    pub(super) fn append_codex_binds<'a>(
        words: &mut Vec<String>,
        bound_dests: &mut Vec<&'a Path>,
        engine_home: &'a Path,
        tmpdir: &Path,
        plan: &CodexDataPlan,
    ) {
        bound_dests.push(engine_home);
        words.extend([
            "--bind".to_string(),
            path_word(&plan.worker_home),
            path_word(engine_home),
        ]);
        for (src, rel, _is_dir) in &plan.ro_overlays {
            words.extend([
                "--ro-bind".to_string(),
                path_word(src),
                path_word(&engine_home.join(rel)),
            ]);
        }
        words.extend([
            "--bind".to_string(),
            path_word(&plan.host_sessions),
            path_word(&engine_home.join("sessions")),
            "--bind".to_string(),
            path_word(tmpdir),
            path_word(tmpdir),
            "--setenv".to_string(),
            "CODEX_HOME".to_string(),
            path_word(engine_home),
        ]);
    }

    pub(super) fn append_gemini_binds<'a>(
        words: &mut Vec<String>,
        bound_dests: &mut Vec<&'a Path>,
        engine_home: &'a Path,
        tmpdir: &Path,
        plan: &GeminiDataPlan,
    ) {
        bound_dests.push(engine_home);
        words.extend([
            "--bind".to_string(),
            path_word(&plan.worker_home),
            path_word(engine_home),
        ]);
        for (src, rel, _is_dir) in &plan.ro_overlays {
            words.extend([
                "--ro-bind".to_string(),
                path_word(src),
                path_word(&engine_home.join(rel)),
            ]);
        }
        words.extend([
            "--bind".to_string(),
            path_word(&plan.host_sessions),
            path_word(&engine_home.join("sessions")),
            "--bind".to_string(),
            path_word(tmpdir),
            path_word(tmpdir),
            "--setenv".to_string(),
            "GEMINI_CLI_HOME".to_string(),
            path_word(engine_home),
        ]);
    }
}
