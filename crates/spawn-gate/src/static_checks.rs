//! Pre-build and pre-run static gate checks (`#386`).
//!
//! Replaces the shell/AWK static-check block in `scripts/rsi/gate.sh` with
//! typed Rust checks over NUL-delimited `git diff -z` paths, structurally
//! parsed `Cargo.toml` build keys, workspace lint inheritance, lexer-aware
//! crate-level lint attributes, symlink-aware tree walks, and
//! `spawn-check` AST test-quality audits on touched Rust ranges.
//!
//! Fail-closed philosophy: a manifest that cannot be decoded or parsed is a
//! deterministic [`StaticRejection`] (CLI exit 1), never a harness error
//! (exit 2). A watched gate input reached through a symbolic link is likewise
//! rejected deterministically: the walk uses `symlink_metadata` and never
//! follows symlinks.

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

/// Classification of a directory entry observed by the symlink-aware walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalkEntryKind {
    /// A regular file (lstat reports a plain file).
    File,
    /// A symbolic link (classified with `symlink_metadata`, never followed).
    Symlink,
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

    // A path containing a control separator can break the NUL-delimited
    // contract and the shell-side line protocol. CR is rejected with the same
    // deterministic reason as LF; the control byte is rendered as `?`.
    let control_paths: Vec<String> = changed
        .iter()
        .filter(|p| p.contains('\n') || p.contains('\r'))
        .take(3)
        .map(|p| p.replace(['\n', '\r'], "?"))
        .collect();
    if !control_paths.is_empty() {
        return Ok(Some(StaticRejection {
            stdout_lines: vec![format!(
                "| a changed path holds a newline: {} ",
                control_paths.join(" ")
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
    // Watched gate inputs reached through symlinks are rejected before any
    // content audit: the extracted tree is expected to contain plain files
    // (the repository tracks zero symlinks).
    let symlink_hits = watched_symlink_hits(candidate_dir)?;
    if !symlink_hits.is_empty() {
        return Ok(Some(symlink_rejection("candidate", &symlink_hits)));
    }

    let manifests = collect_files_named(candidate_dir, &["Cargo.toml"])?;
    let mut build_hits: Vec<String> = Vec::new();
    let mut malformed: Vec<(String, String)> = Vec::new();
    for rel in manifests {
        let stripped = rel.strip_prefix("./").unwrap_or(&rel);
        let full = candidate_dir.join(stripped);
        let bytes =
            fs::read(&full).map_err(|err| format!("cannot read `{}`: {err}", full.display()))?;
        // Non-UTF8 manifests cannot be TOML-audited; fail closed as a
        // deterministic rejection rather than a harness error.
        let Ok(text) = std::str::from_utf8(&bytes) else {
            malformed.push((
                stripped.to_string(),
                "manifest is not valid UTF-8".to_string(),
            ));
            continue;
        };
        match toml::from_str::<toml::Table>(text) {
            Ok(table) => {
                if table_contains_build_key(&table) {
                    build_hits.push(stripped.to_string());
                }
            }
            Err(err) => {
                malformed.push((stripped.to_string(), one_line(&err.to_string())));
            }
        }
    }

    if !malformed.is_empty() {
        malformed.sort_by(|a, b| a.0.cmp(&b.0));
        let detail = malformed
            .iter()
            .map(|(rel, err)| format!("{rel} ({err})"))
            .collect::<Vec<_>>()
            .join(" ");
        let rels = malformed
            .iter()
            .map(|(rel, _)| rel.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        return Ok(Some(StaticRejection {
            stdout_lines: vec![format!(
                "| candidate Cargo.toml is malformed and cannot be audited: {detail} "
            )],
            reason: format!("candidate Cargo.toml does not parse: {rels}"),
        }));
    }

    if build_hits.is_empty() {
        return Ok(None);
    }
    build_hits.sort();
    Ok(Some(StaticRejection {
        stdout_lines: vec![format!(
            "| candidate names a build script in: {} ",
            build_hits.join(" ")
        )],
        reason: "candidate adds build-time code (a build key in Cargo.toml)".to_string(),
    }))
}

/// Recursively look for a table key exactly named `build` at any depth.
/// This covers `[package] build = "..."`, dotted `package.build = "..."`,
/// inline tables (`package = { build = "..." }`), quoted keys, and arrays of
/// tables, while leaving `[build-dependencies]` and
/// `[profile.dev.build-override]` untouched because their keys differ.
fn table_contains_build_key(table: &toml::Table) -> bool {
    table
        .iter()
        .any(|(key, value)| key == "build" || value_contains_build_key(value))
}

fn value_contains_build_key(value: &toml::Value) -> bool {
    match value {
        toml::Value::Table(inner) => table_contains_build_key(inner),
        toml::Value::Array(items) => items.iter().any(value_contains_build_key),
        _ => false,
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Names of gate inputs whose symlink form is never accepted.
fn is_watched_input_name(name: &str) -> bool {
    name == "Cargo.toml"
        || name == "clippy.toml"
        || name == ".clippy.toml"
        || Path::new(name).extension().is_some_and(|ext| ext == "rs")
}

/// Return sorted `./relative` paths of watched gate inputs that are symlinks.
fn watched_symlink_hits(root: &Path) -> Result<Vec<String>, String> {
    let mut hits = Vec::new();
    if !root.exists() {
        return Ok(hits);
    }
    walk_tree(root, root, &mut |rel, name, kind| {
        if kind == WalkEntryKind::Symlink && is_watched_input_name(name) {
            hits.push(rel.to_string());
        }
    })?;
    hits.sort();
    Ok(hits)
}

fn symlink_rejection(side: &str, hits: &[String]) -> StaticRejection {
    StaticRejection {
        stdout_lines: vec![format!(
            "| {side} tree contains a symlinked gate input; symlinks are not followed: {} ",
            hits.join(" ")
        )],
        reason: format!(
            "{side} tree contains a symlinked Cargo.toml, Rust source, or lint configuration"
        ),
    }
}

fn check_lints_stage(
    base_dir: &Path,
    candidate_dir: &Path,
) -> Result<Option<StaticRejection>, String> {
    // Symlink audit for both sides before any content comparison.
    for (root, side) in [(base_dir, "base"), (candidate_dir, "candidate")] {
        let hits = watched_symlink_hits(root)?;
        if !hits.is_empty() {
            return Ok(Some(symlink_rejection(side, &hits)));
        }
    }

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

/// Insert every gate-relevant inner attribute of `content` into `out` as
/// `"<rel>|<compact-attr>"`. Extraction is lexer-aware so attributes that
/// only appear in comments or literals are never counted.
fn extract_crate_lints_into(rel: &str, content: &str, out: &mut BTreeSet<String>) {
    for compact in extract_inner_attrs(content) {
        if is_crate_lint_attr(&compact) {
            out.insert(format!("{rel}|{compact}"));
        }
    }
}

fn is_crate_lint_attr(attr: &str) -> bool {
    attr.starts_with("#![allow(")
        || attr.starts_with("#![expect(")
        || attr.starts_with("#![warn(")
        || attr.starts_with("#![deny(")
        || attr.starts_with("#![forbid(")
        || attr.starts_with("#![cfg_attr(")
}

/// Return every compacted inner attribute (`#![...]`) in `content`, with all
/// whitespace removed. Comment text (line and nested block comments),
/// ordinary strings with escapes, raw strings (`r#"..."#` and `r##"..."##`),
/// byte strings (`b"..."` / `br#"..."#`), and char literals are skipped so
/// that commented or stringified attributes cannot influence the diff.
fn extract_inner_attrs(content: &str) -> Vec<String> {
    let bytes = content.as_bytes();
    let n = bytes.len();
    let mut attrs = Vec::new();
    let mut pos = 0usize;
    while pos < n {
        if let Some(next) = skip_lexed_token(bytes, pos) {
            pos = next;
            continue;
        }
        if bytes[pos] == b'#' && pos + 1 < n && bytes[pos + 1] == b'!' {
            let mut j = pos + 2;
            while j < n && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if j < n
                && bytes[j] == b'['
                && let Some(end) = scan_balanced_attr(bytes, j)
                && let Ok(text) = std::str::from_utf8(&bytes[pos..=end])
            {
                let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
                attrs.push(compact);
                pos = end + 1;
                continue;
            }
        }
        pos += 1;
    }
    attrs
}

/// Skip one comment or literal token starting at `pos`. Returns the index
/// just past the token, or `None` when `pos` starts ordinary code.
fn skip_lexed_token(bytes: &[u8], pos: usize) -> Option<usize> {
    let n = bytes.len();
    if pos + 1 < n && bytes[pos] == b'/' {
        if bytes[pos + 1] == b'/' {
            return Some(skip_line_comment(bytes, pos));
        }
        if bytes[pos + 1] == b'*' {
            return Some(skip_block_comment(bytes, pos));
        }
    }
    if bytes[pos] == b'r'
        && let Some(end) = raw_string_span(bytes, pos)
    {
        return Some(end);
    }
    if bytes[pos] == b'b'
        && pos + 1 < n
        && bytes[pos + 1] == b'r'
        && let Some(end) = raw_string_span(bytes, pos + 1)
    {
        return Some(end);
    }
    if bytes[pos] == b'b' && pos + 1 < n && bytes[pos + 1] == b'"' {
        return Some(skip_quoted_string(bytes, pos + 1));
    }
    if bytes[pos] == b'"' {
        return Some(skip_quoted_string(bytes, pos));
    }
    if bytes[pos] == b'\'' {
        return skip_char_literal(bytes, pos);
    }
    None
}

fn skip_line_comment(bytes: &[u8], start: usize) -> usize {
    let n = bytes.len();
    let mut j = start + 2;
    while j < n && bytes[j] != b'\n' {
        j += 1;
    }
    if j < n {
        j += 1; // consume the line feed
    }
    j
}

/// Skip a Rust block comment, which nests. Returns the index just past `*/`.
fn skip_block_comment(bytes: &[u8], start: usize) -> usize {
    let n = bytes.len();
    let mut depth = 1usize;
    let mut j = start + 2;
    while j < n && depth > 0 {
        if j + 1 < n && bytes[j] == b'/' && bytes[j + 1] == b'*' {
            depth += 1;
            j += 2;
        } else if j + 1 < n && bytes[j] == b'*' && bytes[j + 1] == b'/' {
            depth -= 1;
            j += 2;
        } else {
            j += 1;
        }
    }
    j
}

/// If `bytes[start]` is `r` followed by zero or more `#` and a `"`, return
/// the index just past the matching raw-string closing delimiter. An
/// unterminated raw string spans to end of input.
fn raw_string_span(bytes: &[u8], start: usize) -> Option<usize> {
    let n = bytes.len();
    let mut j = start + 1;
    let mut hashes = 0usize;
    while j < n && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= n || bytes[j] != b'"' {
        return None;
    }
    j += 1; // consume the opening quote
    while j < n {
        if bytes[j] == b'"' {
            let mut counted = 0usize;
            let mut m = j + 1;
            while m < n && bytes[m] == b'#' && counted < hashes {
                counted += 1;
                m += 1;
            }
            if counted == hashes {
                return Some(m);
            }
            j = m;
        } else {
            j += 1;
        }
    }
    Some(n)
}

/// Skip an ordinary or byte string whose opening quote is at `quote`,
/// honoring backslash escapes.
fn skip_quoted_string(bytes: &[u8], quote: usize) -> usize {
    let n = bytes.len();
    let mut j = quote + 1;
    while j < n {
        match bytes[j] {
            b'\\' => {
                j += 1;
                if j < n {
                    j += 1; // skip the escaped byte (quote, backslash, newline, ...)
                }
            }
            b'"' => return j + 1,
            _ => j += 1,
        }
    }
    j
}

/// Skip a char literal starting at the opening `'`. Returns the index just
/// past the closing quote, or `None` when the apostrophe starts a lifetime
/// or malformed token.
fn skip_char_literal(bytes: &[u8], quote: usize) -> Option<usize> {
    let n = bytes.len();
    let mut j = quote + 1;
    if j >= n {
        return None;
    }
    if bytes[j] == b'\\' {
        j += 1;
        if j >= n {
            return None;
        }
        if bytes[j] == b'u' {
            j += 1;
            if j >= n || bytes[j] != b'{' {
                return None;
            }
            j += 1;
            while j < n && bytes[j] != b'}' {
                j += 1;
            }
            if j >= n {
                return None;
            }
            j += 1; // consume `}`
        } else if bytes[j] == b'x' {
            j += 1;
            for _ in 0..2 {
                if j >= n {
                    return None;
                }
                j += 1;
            }
        } else {
            j += 1; // one escaped character
        }
    } else {
        // One literal character, possibly multi-byte UTF-8.
        j += utf8_lead_len(bytes[j]).min(n - j);
    }
    if j >= n || bytes[j] != b'\'' {
        return None;
    }
    Some(j + 1)
}

/// Byte length of the UTF-8 character whose first byte is `first`.
fn utf8_lead_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

/// Scan from the opening `[` at `open` to the matching closing `]`, counting
/// bracket depth while skipping comments and literals so brackets inside
/// them do not affect the balance.
fn scan_balanced_attr(bytes: &[u8], open: usize) -> Option<usize> {
    let n = bytes.len();
    let mut depth = 1usize;
    let mut j = open + 1;
    while j < n {
        if let Some(next) = skip_lexed_token(bytes, j) {
            j = next;
            continue;
        }
        match bytes[j] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
        j += 1;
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
    walk_tree(root, root, &mut |rel, file_name, kind| {
        if kind == WalkEntryKind::File && names.contains(&file_name) {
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
    walk_tree(root, root, &mut |rel, file_name, kind| {
        if kind == WalkEntryKind::File
            && Path::new(file_name)
                .extension()
                .is_some_and(|ext| ext == "rs")
        {
            out.push(rel.to_string());
        }
    })?;
    out.sort();
    Ok(out)
}

/// Recursively walk `dir` in sorted entry order. Directory entries are
/// recursed into only when `symlink_metadata` reports a real directory;
/// symlinks are reported as [`WalkEntryKind::Symlink`] and never followed.
fn walk_tree(
    root: &Path,
    dir: &Path,
    visit: &mut impl FnMut(&str, &str, WalkEntryKind),
) -> Result<(), String> {
    let mut entries: Vec<(String, PathBuf, fs::FileType)> = Vec::new();
    let rd =
        fs::read_dir(dir).map_err(|err| format!("cannot read dir `{}`: {err}", dir.display()))?;
    for item in rd {
        let entry = item.map_err(|err| format!("dir entry `{}`: {err}", dir.display()))?;
        // `DirEntry::file_type` is lstat-based and does not follow symlinks.
        let ft = entry
            .file_type()
            .map_err(|err| format!("file_type `{}`: {err}", entry.path().display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        entries.push((name, entry.path(), ft));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path, ft) in entries {
        let rel_str = rel_path_string(root, &path)?;
        if ft.is_dir() {
            walk_tree(root, &path, visit)?;
        } else if ft.is_file() {
            visit(&rel_str, &name, WalkEntryKind::File);
        } else if ft.is_symlink() {
            visit(&rel_str, &name, WalkEntryKind::Symlink);
        }
    }
    Ok(())
}

fn rel_path_string(root: &Path, path: &Path) -> Result<String, String> {
    let rel_path = path
        .strip_prefix(root)
        .map_err(|err| format!("strip prefix `{}`: {err}", path.display()))?;
    Ok(format!(
        "./{}",
        rel_path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/")
    ))
}

#[cfg(test)]
mod lexer_tests {
    use super::*;

    #[test]
    fn extracts_only_real_inner_attrs() {
        let src = "#![deny(missing_docs)]\n\
                   // #![allow(line_comment)]\n\
                   /* #![allow(block_comment)] */\n\
                   /* nested /* inner */ #![allow(nested_block)] */\n\
                   let a = \"#![allow(string)]\";\n\
                   let b = r#\"#![allow(raw)]\"#;\n\
                   let c = r##\"#![allow(raw_hash)]\"##;\n\
                   let d = b\"#![allow(byte_string)]\";\n\
                   let e = br#\"#![allow(byte_raw)]\"#;\n\
                   let f = '#';\n\
                   let g = '\\u{23}';\n";
        let attrs = extract_inner_attrs(src);
        assert_eq!(
            attrs,
            vec!["#![deny(missing_docs)]".to_string()],
            "commented/stringified attributes must not be extracted: {attrs:?}"
        );
    }

    #[test]
    fn extracts_multiline_and_balanced_attrs() {
        let src = "#![allow(\n    clippy::all,\n    dead_code,\n)]\n\
                    #![doc = \"a]b\"]\n\
                    #![cfg_attr(feature = \"x\", allow(unused))]\n";
        let attrs = extract_inner_attrs(src);
        assert!(
            attrs.contains(&"#![allow(clippy::all,dead_code,)]".to_string()),
            "multiline attr compacted: {attrs:?}"
        );
        assert!(
            attrs.contains(&"#![doc=\"a]b\"]".to_string()),
            "bracket inside string must not close the attr: {attrs:?}"
        );
        assert!(
            attrs.contains(&"#![cfg_attr(feature=\"x\",allow(unused))]".to_string()),
            "nested parens/strings: {attrs:?}"
        );
    }

    #[test]
    fn lifetime_apostrophe_is_not_a_char_literal() {
        let src = "fn f<'a>(x: &'a str) -> &'a str { x }\n#![allow(real)]\n";
        let attrs = extract_inner_attrs(src);
        assert_eq!(attrs, vec!["#![allow(real)]".to_string()]);
    }

    #[test]
    fn build_key_detection_is_structural() {
        let parse = |s: &str| toml::from_str::<toml::Table>(s).expect("valid TOML");
        assert!(table_contains_build_key(&parse(
            "[package]\nbuild = \"gen.rs\"\n"
        )));
        assert!(table_contains_build_key(&parse(
            "package = { name = \"x\", \"build\" = \"gen.rs\" }\n"
        )));
        assert!(table_contains_build_key(&parse(
            "package.build = \"gen.rs\"\n"
        )));
        assert!(table_contains_build_key(&parse(
            "[[bin]]\nname = \"x\"\nbuild = false\n"
        )));
        assert!(!table_contains_build_key(&parse(
            "# build = \"commented.rs\"\n[package]\nname = \"x\"\n"
        )));
        assert!(!table_contains_build_key(&parse(
            "[build-dependencies]\ncc = \"1\"\n[profile.dev.build-override]\nopt-level = 1\n"
        )));
        assert!(!table_contains_build_key(&parse(
            "[package]\nname = \"x\"\ndescription = \"the build key is just prose\"\n"
        )));
    }

    #[test]
    fn control_path_rejection_covers_cr_and_lf() {
        let dir = std::env::temp_dir().join(format!(
            "spawn-gate-static-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let nul = dir.join("changed.nul");
        let protected = dir.join("protected");
        fs::write(&nul, b"src/a.rs\0src/b\rweird.rs\0".as_slice()).unwrap();
        fs::write(&protected, b"").unwrap();
        let rej = check_paths_stage(&nul, &protected)
            .unwrap()
            .expect("CR path must reject");
        assert_eq!(rej.reason, "a changed path holds a newline");
        assert_eq!(
            rej.stdout_lines,
            vec!["| a changed path holds a newline: src/b?weird.rs ".to_string()]
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
