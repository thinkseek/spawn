//! Cargo manifest and Rust crate-level lint policy audits.
//!
//! Enforces workspace lint inheritance (`[lints] workspace = true`) for new
//! crates, blocks weakening `[lints]` overrides, rejects `build =` /
//! `proc-macro = true`, and flags crate/module-level `#![allow(...)]`
//! smuggling or missing `#![forbid(unsafe_code)]`.
//!
//! The manifest audit parses real TOML ([`toml::Value`]) so dotted keys
//! (`package.build = "..."`, `lib.proc-macro = true`,
//! `lints.clippy.all = "allow"`) and inline tables
//! (`package = { build = "..." }`) are inspected with the same structural
//! rules as `[section]` headers. The Rust attribute audit walks file-level
//! inner attributes and every inline `mod` recursively, parses payloads with
//! `syn::Meta`, and recurses into `#[cfg_attr(cond, ...)]` payloads.

use syn::spanned::Spanned;
use syn::{Attribute, Item, Meta, Token};
use toml::Value as TomlValue;

use crate::{CheckKind, Diagnostic, Severity};

/// Parse a comma-separated attribute payload (`Meta` list). syn 3 no longer
/// implements `Parse` for `Punctuated` directly, so the terminated list is
/// parsed through a small wrapper.
fn parse_meta_entries(tokens: &proc_macro2::TokenStream) -> Result<Vec<Meta>, syn::Error> {
    struct MetaEntries(Vec<Meta>);

    impl syn::parse::Parse for MetaEntries {
        fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
            let mut entries = Vec::new();
            while !input.is_empty() {
                entries.push(input.parse::<Meta>()?);
                if input.peek(Token![,]) {
                    input.parse::<Token![,]>()?;
                }
            }
            Ok(MetaEntries(entries))
        }
    }

    syn::parse2::<MetaEntries>(tokens.clone()).map(|entries| entries.0)
}

/// Audit a `Cargo.toml` manifest for lint inheritance and build-time hooks.
pub fn audit_cargo_manifest(path: &str, toml_source: &str, is_new_crate: bool) -> Vec<Diagnostic> {
    let root = match toml::from_str::<TomlValue>(toml_source) {
        Ok(value) => value,
        Err(err) => {
            let (line, column) = err.span().map_or((1, 0), |range| {
                byte_offset_to_line_col(toml_source, range.start)
            });
            return vec![Diagnostic::new(
                path,
                line,
                column + 1,
                Severity::Error,
                CheckKind::ParseError,
                format!("failed to parse Cargo.toml: {err}"),
            )];
        }
    };

    let mut diagnostics = Vec::new();
    let Some(table) = root.as_table() else {
        diagnostics.push(Diagnostic::new(
            path,
            1,
            1,
            Severity::Error,
            CheckKind::ParseError,
            "Cargo.toml root must be a TOML table",
        ));
        return diagnostics;
    };

    let has_package = table.contains_key("package");
    check_package_build(table, path, &mut diagnostics);
    check_lib_proc_macro(table, path, &mut diagnostics);
    let (saw_lints_section, saw_workspace_lints_true) =
        check_lints_table(table, path, &mut diagnostics);
    check_workspace_lints(table, path, &mut diagnostics);

    if is_new_crate && has_package && (!saw_lints_section || !saw_workspace_lints_true) {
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

/// TOML table map type used by the parsed manifest root.
type TomlTable = toml::map::Map<String, TomlValue>;

/// Flag `package.build = "script.rs"` in any TOML spelling (section key,
/// dotted key, or inline table). `build = false` disables build-script
/// discovery and executes nothing, so it is not flagged.
fn check_package_build(table: &TomlTable, path: &str, diagnostics: &mut Vec<Diagnostic>) {
    let Some(package) = table.get("package").and_then(TomlValue::as_table) else {
        return;
    };
    let Some(script) = package.get("build").and_then(TomlValue::as_str) else {
        return;
    };
    diagnostics.push(Diagnostic::new(
        path,
        1,
        1,
        Severity::Error,
        CheckKind::BuildTimeConfig,
        format!("Cargo.toml defines a `package.build = \"{script}\"` build script key"),
    ));
}

/// Flag `[lib] proc-macro = true` in section, dotted, or inline spelling.
fn check_lib_proc_macro(table: &TomlTable, path: &str, diagnostics: &mut Vec<Diagnostic>) {
    let Some(lib) = table.get("lib").and_then(TomlValue::as_table) else {
        return;
    };
    if lib.get("proc-macro").and_then(TomlValue::as_bool) == Some(true) {
        diagnostics.push(Diagnostic::new(
            path,
            1,
            1,
            Severity::Error,
            CheckKind::BuildTimeConfig,
            "Cargo.toml defines a `[lib] proc-macro = true` library target",
        ));
    }
}

/// Inspect the `[lints]` table: only `workspace = true` is permitted.
/// Returns `(saw_lints_section, saw_workspace_true)`.
fn check_lints_table(
    table: &TomlTable,
    path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> (bool, bool) {
    let Some(lints) = table.get("lints") else {
        return (false, false);
    };
    let mut saw_workspace_true = false;
    match lints {
        TomlValue::Table(lints_table) => {
            for (key, value) in lints_table {
                if key == "workspace" {
                    if value.as_bool() == Some(true) {
                        saw_workspace_true = true;
                    } else {
                        diagnostics.push(Diagnostic::new(
                            path,
                            1,
                            1,
                            Severity::Error,
                            CheckKind::LintOverride,
                            "`[lints] workspace` must be `true`",
                        ));
                    }
                } else {
                    diagnostics.push(Diagnostic::new(
                        path,
                        1,
                        1,
                        Severity::Error,
                        CheckKind::LintOverride,
                        format!(
                            "disallowed `[lints]` key `{key}` (only `workspace = true` allowed)"
                        ),
                    ));
                }
            }
        }
        _ => {
            diagnostics.push(Diagnostic::new(
                path,
                1,
                1,
                Severity::Error,
                CheckKind::LintOverride,
                "`lints` must be a TOML table containing only `workspace = true`",
            ));
        }
    }
    (true, saw_workspace_true)
}

/// Reject a candidate manifest defining `[workspace.lints]` (or the dotted
/// `workspace.lints.clippy.all = ...` spelling); workspace policy belongs in
/// the root Cargo.toml.
fn check_workspace_lints(table: &TomlTable, path: &str, diagnostics: &mut Vec<Diagnostic>) {
    let Some(workspace) = table.get("workspace").and_then(TomlValue::as_table) else {
        return;
    };
    if workspace.contains_key("lints") {
        diagnostics.push(Diagnostic::new(
            path,
            1,
            1,
            Severity::Error,
            CheckKind::LintOverride,
            "candidate manifest defines `[workspace.lints]`; workspace lint policy belongs in the root Cargo.toml",
        ));
    }
}

/// Map a byte offset in `source` to a 1-based line and 0-based column.
fn byte_offset_to_line_col(source: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(source.len());
    let mut line = 1usize;
    let mut line_start = 0usize;
    for (idx, ch) in source.char_indices() {
        if idx >= offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            line_start = idx + 1;
        }
    }
    let column = source[line_start..offset].chars().count();
    (line, column)
}

/// Audit crate-level `#![...]` attributes on a Rust source file.
pub fn audit_crate_lint_attrs(path: &str, source: &str, is_crate_root: bool) -> Vec<Diagnostic> {
    audit_crate_lint_attrs_allowing(path, source, is_crate_root, &[])
}

/// Audit crate/module-level lint attributes with an explicit exemption list for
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

    let mut visitor = LintAttrInspector {
        path,
        allowed: allowed_inner_allows,
        diagnostics: Vec::new(),
        has_forbid_unsafe: false,
    };
    // File-level inner attributes (`#![...]`) are `syn::File.attrs`.
    visitor.inspect_attrs(&parsed.attrs);
    // Inline `mod m { ... }` blocks: syn merges the module's inner
    // `#![...]` attributes into `ItemMod.attrs` (with `AttrStyle::Inner`), and
    // recursion covers arbitrarily nested modules.
    visitor.inspect_items(&parsed.items);

    if is_crate_root && !visitor.has_forbid_unsafe {
        visitor.diagnostics.push(Diagnostic::new(
            path,
            1,
            1,
            Severity::Error,
            CheckKind::MissingForbidUnsafe,
            "crate root must declare `#![forbid(unsafe_code)]`",
        ));
    }

    visitor.diagnostics
}

struct LintAttrInspector<'a> {
    path: &'a str,
    allowed: &'a [&'a str],
    diagnostics: Vec<Diagnostic>,
    has_forbid_unsafe: bool,
}

impl LintAttrInspector<'_> {
    fn inspect_items(&mut self, items: &[Item]) {
        for item in items {
            if let Item::Mod(module) = item {
                self.inspect_attrs(&module.attrs);
                if let Some((_, content)) = &module.content {
                    self.inspect_items(content);
                }
            }
        }
    }

    fn inspect_attrs(&mut self, attrs: &[Attribute]) {
        for attr in attrs {
            self.inspect_meta(&attr.meta);
        }
    }

    /// Inspect one parsed attribute payload. `#[cfg_attr(cond, <attrs>...)]`
    /// payloads are parsed as a punctuated `Meta` list and recursed into, so
    /// lint suppressions hidden behind a configuration predicate are audited.
    fn inspect_meta(&mut self, meta: &Meta) {
        let Meta::List(list) = meta else {
            return;
        };
        let directive = list
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string())
            .unwrap_or_default();
        match directive.as_str() {
            "forbid" | "deny" | "allow" | "expect" => self.inspect_lint_list(&directive, list),
            "cfg_attr" => {
                let Ok(metas) = parse_meta_entries(&list.tokens) else {
                    return;
                };
                for inner in &metas {
                    self.inspect_meta(inner);
                }
            }
            _ => {}
        }
    }

    /// Inspect the comma-separated payload of a lint directive.
    ///
    /// The required `#![forbid(unsafe_code)]` marker is matched by EXACT parsed
    /// lint path segments (`["unsafe_code"]`); a decoy such as
    /// `#![forbid(dead_code, reason = "unsafe_code")]` contains a `reason`
    /// name-value pair and a `dead_code` path, never an `unsafe_code` path.
    fn inspect_lint_list(&mut self, directive: &str, list: &syn::MetaList) {
        let Ok(metas) = parse_meta_entries(&list.tokens) else {
            return;
        };
        for meta in &metas {
            let Meta::Path(path) = meta else {
                // `reason = "..."` and other name-value/list payloads are not
                // lint paths.
                continue;
            };
            let segments: Vec<String> = path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect();
            let lint_name = segments.join("::");
            if directive == "forbid" && segments == ["unsafe_code"] {
                self.has_forbid_unsafe = true;
            }
            if directive == "allow" || directive == "expect" {
                let normalized = lint_name.replace(' ', "");
                let exempted = self
                    .allowed
                    .iter()
                    .any(|item| item.replace(' ', "") == normalized);
                if !exempted {
                    let start = path.span().start();
                    self.diagnostics.push(Diagnostic::new(
                        self.path,
                        start.line,
                        start.column + 1,
                        Severity::Error,
                        CheckKind::DisallowedCrateAllow,
                        format!("disallowed crate/module-level `#{directive}({lint_name})`"),
                    ));
                }
            }
        }
    }
}
