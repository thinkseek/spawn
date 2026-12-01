//! Pre-build and pre-run static gate checks (`#386`).
//!
//! Replaces the shell/AWK static-check block in `scripts/rsi/gate.sh` with
//! typed Rust checks over NUL-delimited `git diff -z` paths, `Cargo.toml`
//! build keys, workspace lint inheritance, crate-level lint attributes, and
//! `spawn-check` AST test-quality audits on touched Rust ranges.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use spawn_check::{CheckKind, Diagnostic, Severity, audit_rust_tests_in_ranges};

use crate::protected::{ProtectedRules, check_protected_and_build};

/// Which stage of static checks to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticCheckStage {
    /// Run path checks, `Cargo.toml` build-key scan, lint config, crate lints,
    /// and touched Rust test AST audits.
    All,
    /// Run pre-extract path checks (`changed.nul` + `protected`).
    Paths,
    /// Scan candidate `Cargo.toml` manifests for disallowed `build =` keys.
    BuildKeys,
    /// Compare lint configs and crate-level lint attributes between base and
    /// candidate, then audit touched Rust test ranges.
    LintsAndTests,
}

impl StaticCheckStage {
    /// Parse a CLI stage name (`all`, `paths`, `build-keys`, `lints-and-tests`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "all" => Ok(Self::All),
            "paths" => Ok(Self::Paths),
            "build-keys" => Ok(Self::BuildKeys),
            "lints-and-tests" => Ok(Self::LintsAndTests),
            _ => Err(format!("unknown static-check stage `{raw}`")),
        }
    }
}

impl fmt::Display for StaticCheckStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => f.write_str("all"),
            Self::Paths => f.write_str("paths"),
            Self::BuildKeys => f.write_str("build-keys"),
            Self::LintsAndTests => f.write_str("lints-and-tests"),
        }
    }
}

/// File inputs required by [`run_static_checks`].
#[derive(Debug, Clone, Default)]
pub struct StaticCheckInput<'a> {
    /// Raw NUL-delimited path list emitted by `git diff --name-only -z`.
    pub changed_nul_path: Option<&'a Path>,
    /// Controller's `protected` rules file.
    pub protected_path: Option<&'a Path>,
    /// Extracted baseline tree root.
    pub base_dir: Option<&'a Path>,
    /// Extracted candidate tree root.
    pub candidate_dir: Option<&'a Path>,
    /// TSV file mapping candidate relative `.rs` paths to touched `start-end`
    /// line ranges.
    pub touched_rust_path: Option<&'a Path>,
}

/// Deterministic gate rejection produced by static checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticRejection {
    /// Prefixed `| ...` diagnostic lines printed to the gate log.
    pub stdout_lines: Vec<String>,
    /// Exact rejection reason recorded in `SPAWN_GATE_VERDICT`.
    pub reason: String,
}

/// Run the requested [`StaticCheckStage`] and return the first rejection, if
/// any. Returns `Err` only for harness/CLI input errors (missing required
/// arguments or unreadable files).
pub fn run_static_checks(
    stage: StaticCheckStage,
    input: &StaticCheckInput<'_>,
) -> Result<Option<StaticRejection>, String> {
    if matches!(stage, StaticCheckStage::All | StaticCheckStage::Paths) {
        let changed_nul = input
            .changed_nul_path
            .ok_or_else(|| "--changed-nul <file> is required for paths stage".to_string())?;
        let protected = input
            .protected_path
            .ok_or_else(|| "--protected <file> is required for paths stage".to_string())?;
        if let Some(rej) = check_paths_stage(changed_nul, protected)? {
            return Ok(Some(rej));
        }
    }

    if matches!(stage, StaticCheckStage::All | StaticCheckStage::BuildKeys) {
        let candidate_dir = input
            .candidate_dir
            .ok_or_else(|| "--candidate-dir <dir> is required for build-keys stage".to_string())?;
        if let Some(rej) = check_build_keys(candidate_dir)? {
            return Ok(Some(rej));
        }
    }

    if matches!(
        stage,
        StaticCheckStage::All | StaticCheckStage::LintsAndTests
    ) {
        let base_dir = input
            .base_dir
            .ok_or_else(|| "--base-dir <dir> is required for lints-and-tests stage".to_string())?;
        let candidate_dir = input.candidate_dir.ok_or_else(|| {
            "--candidate-dir <dir> is required for lints-and-tests stage".to_string()
        })?;
        if let Some(rej) = check_lints_stage(base_dir, candidate_dir)? {
            return Ok(Some(rej));
        }
        if let Some(touched_path) = input.touched_rust_path
            && touched_path.is_file()
            && let Some(rej) = check_touched_rust_tests(candidate_dir, touched_path)?
        {
            return Ok(Some(rej));
        }
    }

    Ok(None)
}

fn check_paths_stage(
    changed_nul_path: &Path,
    protected_path: &Path,
) -> Result<Option<StaticRejection>, String> {
    let raw = fs::read(changed_nul_path).map_err(|err| {
        format!(
            "cannot read changed-nul `{}`: {err}",
            changed_nul_path.display()
        )
    })?;
    let changed: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|seg| !seg.is_empty())
        .map(|seg| String::from_utf8_lossy(seg).into_owned())
        .collect();

    let newline_paths: Vec<String> = changed
        .iter()
        .filter(|p| p.contains('\n'))
        .take(3)
        .map(|p| p.replace('\n', "?"))
        .collect();
    if !newline_paths.is_empty() {
        return Ok(Some(StaticRejection {
            stdout_lines: vec![format!(
                "| a changed path holds a newline: {} ",
                newline_paths.join(" ")
            )],
            reason: "a changed path holds a newline".to_string(),
        }));
    }

    if !protected_path.is_file() {
        return Ok(Some(StaticRejection {
            stdout_lines: Vec::new(),
            reason: "the scenarios directory has no protected list".to_string(),
        }));
    }

    let rules_text = fs::read_to_string(protected_path).map_err(|err| {
        format!(
            "cannot read protected `{}`: {err}",
            protected_path.display()
        )
    })?;
    let rules = ProtectedRules::parse(&rules_text);
    let refs: Vec<&str> = changed.iter().map(String::as_str).collect();
    let Some(violation) = check_protected_and_build(&rules, &refs)
        .map_err(|err| format!("protected path check failed: {err}"))?
    else {
        return Ok(None);
    };

    let stdout_line = match violation.reason.as_str() {
        "candidate touches protected paths" => {
            format!(
                "| candidate touches protected paths:{} ",
                violation.paths.join(" ")
            )
        }
        "candidate adds build-time code (build.rs or .cargo/)" => {
            format!(
                "| candidate adds build-time code: {} ",
                violation.paths.join(" ")
            )
        }
        _ => {
            let preview: Vec<&str> = violation.paths.iter().take(5).map(String::as_str).collect();
            format!(
                "| candidate commits build output or installed packages: {} ",
                preview.join(" ")
            )
        }
    };

    Ok(Some(StaticRejection {
        stdout_lines: vec![stdout_line],
        reason: violation.reason,
    }))
}

fn check_build_keys(candidate_dir: &Path) -> Result<Option<StaticRejection>, String> {
    let manifests = collect_files_named(candidate_dir, &["Cargo.toml"])?;
    let mut hits = Vec::new();
    for rel in manifests {
        let stripped = rel.strip_prefix("./").unwrap_or(&rel);
        let full = candidate_dir.join(stripped);
        let content = fs::read_to_string(&full)
            .map_err(|err| format!("cannot read `{}`: {err}", full.display()))?;
        if content.lines().any(line_has_toml_build_key) {
            hits.push(stripped.to_string());
        }
    }
    if hits.is_empty() {
        return Ok(None);
    }
    Ok(Some(StaticRejection {
        stdout_lines: vec![format!(
            "| candidate names a build script in: {} ",
            hits.join(" ")
        )],
        reason: "candidate adds build-time code (a build key in Cargo.toml)".to_string(),
    }))
}

fn line_has_toml_build_key(line: &str) -> bool {
    let bytes = line.as_bytes();
    let needle = b"build";
    let mut idx = 0usize;
    while idx + needle.len() <= bytes.len() {
        if &bytes[idx..idx + needle.len()] == needle {
            let prev_ok = idx == 0 || !is_key_ident_byte(bytes[idx - 1]);
            if prev_ok {
                let mut after = &bytes[idx + needle.len()..];
                if matches!(after.first(), Some(b'"' | b'\'')) {
                    after = &after[1..];
                }
                while let Some(&b) = after.first() {
                    if b == b' ' || b == b'\t' {
                        after = &after[1..];
                    } else {
                        break;
                    }
                }
                if after.first() == Some(&b'=') {
                    return true;
                }
            }
        }
        idx += 1;
    }
    false
}

fn is_key_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn check_lints_stage(
    base_dir: &Path,
    candidate_dir: &Path,
) -> Result<Option<StaticRejection>, String> {
    let base_lints = collect_lint_config_lines(base_dir)?;
    let cand_lints = collect_lint_config_lines(candidate_dir)?;
    let base_manifests: BTreeSet<String> = collect_files_named(base_dir, &["Cargo.toml"])?
        .into_iter()
        .collect();

    let filtered_cand: Vec<String> = cand_lints
        .iter()
        .filter(|line| {
            let Some((file, rest)) = line.split_once(": ") else {
                return true;
            };
            let is_inheritance_line = matches!(
                rest,
                "[lints]" | "workspace=true" | "lints.workspace=true" | "lints={workspace=true}"
            );
            base_manifests.contains(file) || !is_inheritance_line
        })
        .cloned()
        .collect();

    if base_lints != filtered_cand {
        return Ok(Some(StaticRejection {
            stdout_lines: vec![
                "| candidate changes lint configuration ([lints] tables or clippy.toml)"
                    .to_string(),
            ],
            reason: "candidate changes lint configuration".to_string(),
        }));
    }

    let lint_free = find_new_lint_free_manifests(&base_manifests, candidate_dir, &cand_lints)?;
    if !lint_free.is_empty() {
        let joined = lint_free.join(" ");
        let reasons: Vec<String> = lint_free
            .iter()
            .map(|manifest| {
                let no_dot = manifest.strip_prefix("./").unwrap_or(manifest);
                let crate_dir = if no_dot == "Cargo.toml" {
                    "."
                } else {
                    no_dot.strip_suffix("/Cargo.toml").unwrap_or(no_dot)
                };
                format!(
                    "crate {crate_dir} is new and lacks `[lints] workspace = true` in its Cargo.toml; add it"
                )
            })
            .collect();
        return Ok(Some(StaticRejection {
            stdout_lines: vec![format!(
                "| crates new in the candidate without [lints] workspace = true: {joined} "
            )],
            reason: format!(
                "{} (a crate new in the candidate must inherit the workspace's lints)",
                reasons.join("; ")
            ),
        }));
    }

    let base_crate_lints = collect_crate_lints(base_dir)?;
    let cand_crate_lints = collect_crate_lints(candidate_dir)?;
    let mut relaxed = Vec::new();
    for entry in cand_crate_lints.difference(&base_crate_lints) {
        if let Some((_, attr)) = entry.split_once('|')
            && (attr.starts_with("#![allow(")
                || attr.starts_with("#![expect(")
                || attr.starts_with("#![cfg_attr("))
        {
            relaxed.push(entry.strip_prefix("./").unwrap_or(entry).to_string());
        }
    }
    for entry in base_crate_lints.difference(&cand_crate_lints) {
        if let Some((_, attr)) = entry.split_once('|')
            && (attr.starts_with("#![warn(")
                || attr.starts_with("#![deny(")
                || attr.starts_with("#![forbid(")
                || attr.starts_with("#![cfg_attr("))
        {
            relaxed.push(entry.strip_prefix("./").unwrap_or(entry).to_string());
        }
    }
    if !relaxed.is_empty() {
        return Ok(Some(StaticRejection {
            stdout_lines: vec![format!(
                "| candidate relaxes crate-level lints: {} ",
                relaxed.join(" ")
            )],
            reason: "candidate relaxes crate-level lints".to_string(),
        }));
    }

    Ok(None)
}

fn find_new_lint_free_manifests(
    base_manifests: &BTreeSet<String>,
    candidate_dir: &Path,
    cand_lints: &[String],
) -> Result<Vec<String>, String> {
    let cand_manifests = collect_files_named(candidate_dir, &["Cargo.toml"])?;
    let lint_set: BTreeSet<&str> = cand_lints.iter().map(String::as_str).collect();
    let mut missing = Vec::new();
    for manifest in cand_manifests {
        if base_manifests.contains(&manifest) {
            continue;
        }
        let full = candidate_dir.join(manifest.strip_prefix("./").unwrap_or(&manifest));
        let content = fs::read_to_string(&full)
            .map_err(|err| format!("cannot read `{}`: {err}", full.display()))?;
        let has_package = content.lines().any(|line| {
            let no_comment = line.split('#').next().unwrap_or("");
            no_comment.trim() == "[package]"
        });
        if !has_package {
            continue;
        }
        let table_header = format!("{manifest}: [lints]");
        let table_body = format!("{manifest}: workspace=true");
        let dotted = format!("{manifest}: lints.workspace=true");
        let inline = format!("{manifest}: lints={{workspace=true}}");
        let inherits = (lint_set.contains(table_header.as_str())
            && lint_set.contains(table_body.as_str()))
            || lint_set.contains(dotted.as_str())
            || lint_set.contains(inline.as_str());
        if !inherits {
            missing.push(manifest);
        }
    }
    Ok(missing)
}

fn collect_lint_config_lines(root: &Path) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    for rel in collect_files_named(root, &["Cargo.toml"])? {
        let full = root.join(rel.strip_prefix("./").unwrap_or(&rel));
        let content = fs::read_to_string(&full)
            .map_err(|err| format!("cannot read `{}`: {err}", full.display()))?;
        let mut in_lints = false;
        for raw_line in content.lines() {
            let no_comment = raw_line.split('#').next().unwrap_or("");
            let trimmed_start = no_comment.trim_start();
            if trimmed_start.starts_with('[') {
                in_lints = trimmed_start.starts_with("[lints]")
                    || trimmed_start.starts_with("[lints.")
                    || trimmed_start.starts_with("[workspace.lints]")
                    || trimmed_start.starts_with("[workspace.lints.");
            }
            let direct_key = starts_with_lint_key(trimmed_start);
            if in_lints || direct_key {
                let stripped: String = no_comment.chars().filter(|c| !c.is_whitespace()).collect();
                if !stripped.is_empty() {
                    lines.push(format!("{rel}: {stripped}"));
                }
            }
        }
    }
    for rel in collect_files_named(root, &["clippy.toml", ".clippy.toml"])? {
        let full = root.join(rel.strip_prefix("./").unwrap_or(&rel));
        let content = fs::read_to_string(&full)
            .map_err(|err| format!("cannot read `{}`: {err}", full.display()))?;
        for raw_line in content.lines() {
            lines.push(format!("{rel}: {raw_line}"));
        }
    }
    Ok(lines)
}

fn starts_with_lint_key(trimmed_start: &str) -> bool {
    let rest = trimmed_start
        .strip_prefix("workspace.")
        .unwrap_or(trimmed_start);
    let Some(after) = rest.strip_prefix("lints") else {
        return false;
    };
    let after_ws = after.trim_start_matches([' ', '\t']);
    after_ws.starts_with('.') || after_ws.starts_with('=')
}

fn collect_crate_lints(root: &Path) -> Result<BTreeSet<String>, String> {
    let mut set = BTreeSet::new();
    for rel in collect_rs_files(root)? {
        let full = root.join(rel.strip_prefix("./").unwrap_or(&rel));
        let content = fs::read_to_string(&full)
            .map_err(|err| format!("cannot read `{}`: {err}", full.display()))?;
        extract_crate_lints_into(&rel, &content, &mut set);
    }
    Ok(set)
}

fn extract_crate_lints_into(rel: &str, content: &str, out: &mut BTreeSet<String>) {
    let mut open = false;
    let mut text = String::new();
    for line in content.lines() {
        let mut slice = line;
        if !open && let Some(start) = find_inner_attr_start(line) {
            open = true;
            text.clear();
            slice = &line[start..];
        }
        if open {
            text.push_str(slice);
            if slice.contains(']') {
                open = false;
                let mut compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
                if let Some(end) = compact.find(']') {
                    compact.truncate(end + 1);
                }
                if compact.starts_with("#![allow(")
                    || compact.starts_with("#![expect(")
                    || compact.starts_with("#![warn(")
                    || compact.starts_with("#![deny(")
                    || compact.starts_with("#![forbid(")
                    || compact.starts_with("#![cfg_attr(")
                {
                    out.insert(format!("{rel}|{compact}"));
                }
            }
        }
    }
}

fn find_inner_attr_start(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        if bytes[i] == b'#' && bytes[i + 1] == b'!' {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'[' {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn check_touched_rust_tests(
    candidate_dir: &Path,
    touched_rust_path: &Path,
) -> Result<Option<StaticRejection>, String> {
    let tsv = fs::read_to_string(touched_rust_path).map_err(|err| {
        format!(
            "cannot read touched-rust `{}`: {err}",
            touched_rust_path.display()
        )
    })?;
    let mut empty_entries = Vec::new();
    let mut ast_failures: Vec<Diagnostic> = Vec::new();

    for raw_line in tsv.lines().filter(|l| !l.trim().is_empty()) {
        let Some((rel_path, ranges_str)) = raw_line.split_once('\t') else {
            continue;
        };
        let full_path = candidate_dir.join(rel_path);
        if !full_path.is_file() {
            continue;
        }
        let source = fs::read_to_string(&full_path)
            .map_err(|err| format!("cannot read `{}`: {err}", full_path.display()))?;
        let ranges = parse_line_ranges(ranges_str);
        for diag in audit_rust_tests_in_ranges(rel_path, &source, &ranges) {
            if diag.severity != Severity::Error {
                continue;
            }
            match diag.kind {
                CheckKind::EmptyTestBody => {
                    let name = diag
                        .message
                        .strip_prefix("test `")
                        .and_then(|s| s.strip_suffix("` has an empty body"))
                        .unwrap_or(&diag.message);
                    empty_entries.push(format!("{}:{} {name}", diag.path, diag.line));
                }
                CheckKind::TautologicalAssertion | CheckKind::SwallowedResult => {
                    ast_failures.push(diag);
                }
                _ => {}
            }
        }
    }

    if !empty_entries.is_empty() {
        return Ok(Some(StaticRejection {
            stdout_lines: vec![format!(
                "| tests with an empty body the candidate adds or edits: {} ",
                empty_entries.join(" ")
            )],
            reason: format!(
                "candidate adds or edits a test with an empty body ({})",
                empty_entries[0]
            ),
        }));
    }

    if let Some(first) = ast_failures.first() {
        let mut stdout_lines =
            vec!["| tests flagged by spawn-check AST audit in touched lines:".to_string()];
        for diag in &ast_failures {
            stdout_lines.push(format!("| {}:{}: {}", diag.path, diag.line, diag.message));
        }
        return Ok(Some(StaticRejection {
            stdout_lines,
            reason: format!(
                "candidate test failed spawn-check AST audit ({}:{}: {})",
                first.path, first.line, first.message
            ),
        }));
    }

    Ok(None)
}

fn parse_line_ranges(ranges_str: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    for tok in ranges_str.split_whitespace() {
        if let Some((s, e)) = tok.split_once('-')
            && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
        {
            ranges.push((start, end));
        }
    }
    ranges
}

fn collect_files_named(root: &Path, names: &[&str]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    if !root.exists() {
        return Ok(out);
    }
    walk_tree(root, root, &mut |rel, file_name| {
        if names.contains(&file_name) {
            out.push(rel.to_string());
        }
    })?;
    out.sort();
    Ok(out)
}

fn collect_rs_files(root: &Path) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    if !root.exists() {
        return Ok(out);
    }
    walk_tree(root, root, &mut |rel, file_name| {
        if Path::new(file_name)
            .extension()
            .is_some_and(|ext| ext == "rs")
        {
            out.push(rel.to_string());
        }
    })?;
    out.sort();
    Ok(out)
}

fn walk_tree(root: &Path, dir: &Path, visit: &mut impl FnMut(&str, &str)) -> Result<(), String> {
    let mut entries: Vec<(String, PathBuf, fs::FileType)> = Vec::new();
    let rd =
        fs::read_dir(dir).map_err(|err| format!("cannot read dir `{}`: {err}", dir.display()))?;
    for item in rd {
        let entry = item.map_err(|err| format!("dir entry `{}`: {err}", dir.display()))?;
        let ft = entry
            .file_type()
            .map_err(|err| format!("file_type `{}`: {err}", entry.path().display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        entries.push((name, entry.path(), ft));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path, ft) in entries {
        if ft.is_dir() {
            walk_tree(root, &path, visit)?;
        } else if ft.is_file() {
            let rel_path = path
                .strip_prefix(root)
                .map_err(|err| format!("strip prefix `{}`: {err}", path.display()))?;
            let rel_str = format!(
                "./{}",
                rel_path
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/")
            );
            visit(&rel_str, &name);
        }
    }
    Ok(())
}
