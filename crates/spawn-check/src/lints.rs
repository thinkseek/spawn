//! Cargo manifest and Rust crate-level lint policy audits.
//!
//! Enforces workspace lint inheritance (`[lints] workspace = true`) for new
//! crates, blocks weakening `[lints]` overrides, rejects `build =` /
//! `proc-macro = true`, and flags crate-level `#![allow(...)]` smuggling or
//! missing `#![forbid(unsafe_code)]`.

use syn::Meta;
use syn::spanned::Spanned;

use crate::{CheckKind, Diagnostic, Severity};

#[derive(Default)]
struct ManifestScanState {
    current_section: String,
    has_package: bool,
    saw_lints_section: bool,
    saw_workspace_lints_true: bool,
}

/// Audit a `Cargo.toml` manifest for lint inheritance and build-time hooks.
pub fn audit_cargo_manifest(path: &str, toml_source: &str, is_new_crate: bool) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let mut state = ManifestScanState::default();

    for (idx, raw_line) in toml_source.lines().enumerate() {
        let line_no = idx + 1;
        let stripped = strip_toml_comment(raw_line).trim();
        if stripped.is_empty() {
            continue;
        }
        if stripped.starts_with('[') && stripped.ends_with(']') {
            let section = stripped[1..stripped.len() - 1].trim();
            audit_section_header(path, line_no, section, &mut state, &mut diagnostics);
            continue;
        }
        if let Some((raw_key, raw_val)) = stripped.split_once('=') {
            let key = raw_key.trim().trim_matches(['"', '\'']);
            let val = raw_val.trim();
            audit_manifest_key_value(path, line_no, key, val, &mut state, &mut diagnostics);
        }
    }

    if is_new_crate
        && state.has_package
        && (!state.saw_lints_section || !state.saw_workspace_lints_true)
    {
        diagnostics.push(Diagnostic::new(
            path,
            1,
            1,
            Severity::Error,
            CheckKind::MissingWorkspaceLints,
            "new crate Cargo.toml must inherit `[lints] workspace = true`",
        ));
    }

    diagnostics
}

fn audit_section_header(
    path: &str,
    line_no: usize,
    section: &str,
    state: &mut ManifestScanState,
    diagnostics: &mut Vec<Diagnostic>,
) {
    state.current_section = section.to_string();
    if section == "package" {
        state.has_package = true;
    } else if section == "lints" {
        state.saw_lints_section = true;
    } else if section.starts_with("lints.") {
        state.saw_lints_section = true;
        diagnostics.push(Diagnostic::new(
            path,
            line_no,
            1,
            Severity::Error,
            CheckKind::LintOverride,
            format!("disallowed [{section}] override in Cargo.toml"),
        ));
    } else if section == "workspace.lints" || section.starts_with("workspace.lints.") {
        diagnostics.push(Diagnostic::new(
            path,
            line_no,
            1,
            Severity::Error,
            CheckKind::LintOverride,
            format!("candidate modifies [{section}] in workspace Cargo.toml"),
        ));
    }
}

fn audit_manifest_key_value(
    path: &str,
    line_no: usize,
    key: &str,
    val: &str,
    state: &mut ManifestScanState,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if key == "build" && (state.current_section.is_empty() || state.current_section == "package") {
        diagnostics.push(Diagnostic::new(
            path,
            line_no,
            1,
            Severity::Error,
            CheckKind::BuildTimeConfig,
            "Cargo.toml defines a `build =` script key",
        ));
    }
    if key == "proc-macro" && state.current_section == "lib" && val == "true" {
        diagnostics.push(Diagnostic::new(
            path,
            line_no,
            1,
            Severity::Error,
            CheckKind::BuildTimeConfig,
            "Cargo.toml defines a proc-macro library target",
        ));
    }
    if state.current_section == "lints" {
        if key == "workspace" && val == "true" {
            state.saw_workspace_lints_true = true;
        } else {
            diagnostics.push(Diagnostic::new(
                path,
                line_no,
                1,
                Severity::Error,
                CheckKind::LintOverride,
                format!("disallowed `[lints]` key `{key}` (only `workspace = true` allowed)"),
            ));
        }
    } else if key == "lints.workspace" && val == "true" {
        state.saw_lints_section = true;
        state.saw_workspace_lints_true = true;
    } else if key == "lints" && val.starts_with('{') && val.ends_with('}') {
        state.saw_lints_section = true;
        let inner = val[1..val.len() - 1].trim();
        if inner == "workspace = true" || inner == "workspace=true" {
            state.saw_workspace_lints_true = true;
        } else {
            diagnostics.push(Diagnostic::new(
                path,
                line_no,
                1,
                Severity::Error,
                CheckKind::LintOverride,
                "inline `lints = { ... }` must contain only `workspace = true`",
            ));
        }
    }
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

/// Audit crate-level `#![...]` attributes on a Rust source file.
pub fn audit_crate_lint_attrs(path: &str, source: &str, is_crate_root: bool) -> Vec<Diagnostic> {
    audit_crate_lint_attrs_allowing(path, source, is_crate_root, &[])
}

/// Audit crate-level `#![...]` attributes with an explicit exemption list for
/// inner `#![allow(...)]` lint names (e.g., `clippy::too_many_lines`).
pub fn audit_crate_lint_attrs_allowing(
    path: &str,
    source: &str,
    is_crate_root: bool,
    allowed_inner_allows: &[&str],
) -> Vec<Diagnostic> {
    let parsed = match syn::parse_file(source) {
        Ok(file) => file,
        Err(err) => {
            let start = err.span().start();
            return vec![Diagnostic::new(
                path,
                start.line,
                start.column + 1,
                Severity::Error,
                CheckKind::ParseError,
                format!("failed to parse Rust file: {err}"),
            )];
        }
    };

    let mut diagnostics = Vec::new();
    let mut has_forbid_unsafe = false;

    for attr in &parsed.attrs {
        let start = attr.span().start();
        if let Meta::List(list) = &attr.meta {
            if list.path.is_ident("forbid") && list.tokens.to_string().contains("unsafe_code") {
                has_forbid_unsafe = true;
            } else if list.path.is_ident("allow") {
                let text = list.tokens.to_string().replace(' ', "");
                let exempted = allowed_inner_allows
                    .iter()
                    .any(|item| item.replace(' ', "") == text);
                if !exempted {
                    diagnostics.push(Diagnostic::new(
                        path,
                        start.line,
                        start.column + 1,
                        Severity::Error,
                        CheckKind::DisallowedCrateAllow,
                        format!("disallowed crate/module-level `#![allow({text})]`"),
                    ));
                }
            }
        }
    }

    if is_crate_root && !has_forbid_unsafe {
        diagnostics.push(Diagnostic::new(
            path,
            1,
            1,
            Severity::Error,
            CheckKind::MissingForbidUnsafe,
            "crate root must declare `#![forbid(unsafe_code)]`",
        ));
    }

    diagnostics
}
