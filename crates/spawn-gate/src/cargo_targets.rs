//! Cargo target-root discovery for the `spawn-gate audit-rust` CLI
//! (Codex R2 High finding 9, Codex R3 P1 #7 precedence fix).
//!
//! The previous discovery only knew `src/lib.rs`, `src/main.rs`, flat
//! `src/bin/*.rs` files and explicit `[lib]`/`[[bin]] path` entries. It
//! missed the Cargo-standard `src/bin/<name>/main.rs` layout and treated a
//! malformed `Cargo.toml` as "no manifest", silently auditing an incomplete
//! target set. This module implements the Cargo package target rules
//! (implicit autolib/autobins plus explicit targets) as a fallible,
//! deterministic resolver shared by the binary and its integration tests.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Kind of a discovered Cargo crate root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrateTargetKind {
    /// A library target (`[lib]` or implicit `src/lib.rs`).
    Lib,
    /// A binary target (`[[bin]]`, `src/main.rs`, `src/bin/*.rs`,
    /// `src/bin/*/main.rs`).
    Bin,
}

/// One auditable crate root discovered inside a Cargo package directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrateTarget {
    /// Path to the crate-root source file (relative to the resolver root when
    /// the root was relative, otherwise absolute).
    pub path: PathBuf,
    /// Whether the target is a library or a binary.
    pub kind: CrateTargetKind,
    /// Cargo target name (package name for `src/main.rs`, file/directory
    /// stem for auto-discovered bins, manifest-declared name otherwise).
    pub name: String,
}

impl CrateTarget {
    fn new(path: PathBuf, kind: CrateTargetKind, name: impl Into<String>) -> Self {
        Self {
            path,
            kind,
            name: name.into(),
        }
    }
}

/// Discover every Rust crate-root file of the Cargo package rooted at `root`.
///
/// Rules implemented (matching Cargo's target auto-discovery and explicit
/// target inference, verified against Cargo 1.95.0 `cargo metadata`):
///
/// - `src/lib.rs` is the implicit library unless `package.autolib = false`;
///   an explicit `[lib]` table contributes its `path` (default
///   `src/lib.rs` when the table exists without `path`; a missing default is
///   a resolution error).
/// - `src/main.rs` is the implicit package-named binary unless
///   `package.autobins = false`.
/// - Every `src/bin/*.rs` file is an implicit binary named after its stem.
/// - Every `src/bin/<dir>/main.rs` is an implicit binary named `<dir>`.
/// - Every `[[bin]]` entry contributes its explicit `path`. A path-less
///   entry runs Cargo 1.95's exact inference (`resolve_pathless_bin`): the
///   matching inferred candidates are collected first in order
///   `src/main.rs` (only when `bin.name == package.name`),
///   `src/bin/<name>.rs`, `src/bin/<name>/main.rs`; exactly one match wins
///   on every edition. With zero or multiple matches, edition 2015 (and the
///   omitted-edition default) applies the `legacy_bin_path` chain
///   `src/<name>.rs` (only without a library target) -> `src/main.rs` ->
///   `src/bin/main.rs`; editions 2018+ instead raise the not-found (zero)
///   or ambiguity (>=2, naming the first two candidates) error.
/// - The effective edition comes from a literal `package.edition`, or from
///   `edition.workspace = true`. The `[package] workspace = "<path>"`
///   pointer is consulted ONLY when the edition is inherited via
///   `edition.workspace = true`; a literal or omitted `package.edition`
///   ignores the pointer entirely (Codex R6 P1 #3). Under inheritance the
///   edition is read from the package's own `[workspace.package]` (a root
///   package), the explicit pointer target, or the nearest APPLICABLE
///   ancestor `[workspace]` manifest. An ancestor workspace that excludes the
///   package (an `exclude` pattern or directory-prefix matches and no
///   `members` pattern claims it; `members` takes precedence) is skipped and
///   the walk continues to an outer workspace, matching Cargo 1.95
///   `src/cargo/core/workspace.rs:191` (`WorkspaceConfig::get_ws_root` ->
///   `WorkspaceRootConfig::is_excluded`; Codex R7 P1 #1). The selected
///   workspace's `[workspace.package].edition` is the only source; a missing
///   one is a hard error and the walk never falls through to an outer
///   workspace (Codex R6 P1 #4). A relative crate root (e.g. `.`) is
///   lexical-absoluteized before the ancestor walk so invocation from a
///   member directory reaches the ws root.
///
/// Explicit-file mode (`audit-rust <file.rs>`) starts its upward
/// `Cargo.toml` walk from the SUPPLIED path after lexical absolutization
/// only — never after `canonicalize`, so a symlinked bin such as
/// `demo/src/bin/tool.rs -> ../shared/tool_impl.rs` still finds
/// `demo/Cargo.toml`; membership is then confirmed by canonical identity
/// (with lexical equality as the fallback) against the resolved targets
/// (Codex R7 P1 #2).
///
/// A present but unparseable `Cargo.toml`, an unreadable `src/bin`
/// directory, a non-directory `root`, or an unresolvable explicit target is
/// an error so callers fail closed (CLI exit 2) instead of auditing a
/// partial target set. A missing `Cargo.toml` falls back to pure layout
/// discovery (ad-hoc directories).
///
/// Results are deduplicated by path and sorted by path for deterministic
/// output.
// The Cargo rule branches (manifest tables, implicit layouts, explicit
// targets) are one cohesive resolver; splitting them would scatter the
// precedence/dedup logic that the tests pin.
#[allow(clippy::too_many_lines)]
pub fn discover_crate_targets(root: &Path) -> Result<Vec<CrateTarget>, String> {
    if !root.is_dir() {
        return Err(format!("crate root is not a directory: {}", root.display()));
    }
    // Resolve a relative root (the CLI passes `--crate-root .`) to an
    // absolute, lexically normalized path BEFORE the manifest/edition parent
    // walk: `Path::parent()` on `.` yields an empty component, so the
    // ancestor scan would re-read the member manifest and never reach the
    // workspace root, silently falling back to edition 2015 (Codex R5 P1 #5).
    let root = absolutize_root(root)?;

    let mut targets: BTreeMap<PathBuf, CrateTarget> = BTreeMap::new();
    let add = |targets: &mut BTreeMap<PathBuf, CrateTarget>,
               path: PathBuf,
               kind: CrateTargetKind,
               name: String| {
        // Only existing regular files are auditable roots. Symlinks are
        // followed by `is_file` (the audit opens the path itself).
        if path.is_file() {
            targets
                .entry(path.clone())
                .or_insert_with(|| CrateTarget::new(path, kind, name));
        }
    };

    let manifest_path = root.join("Cargo.toml");
    let manifest = match fs::read_to_string(&manifest_path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(format!(
                "cannot read manifest {}: {err}",
                manifest_path.display()
            ));
        }
    };

    let mut package_name = String::new();
    let mut autolib = true;
    let mut autobins = true;
    let mut has_lib_table = false;
    let mut lib_path: Option<String> = None;
    let mut lib_name: Option<String> = None;
    let mut explicit_bins: Vec<(String, Option<String>)> = Vec::new();
    // Cargo's path-less `[[bin]]` inference differs between the 2015
    // legacy layout and editions 2018+ (Codex R4 P1 #6). Omitted edition
    // defaults to 2015, matching Cargo.
    let mut edition = BinEdition::Legacy2015;

    if let Some(text) = &manifest {
        let value = toml::from_str::<toml::Value>(text).map_err(|err| {
            format!(
                "failed to parse Cargo manifest {}: {err}",
                manifest_path.display()
            )
        })?;
        let Some(table) = value.as_table() else {
            return Err(format!(
                "Cargo manifest {} is not a TOML table",
                manifest_path.display()
            ));
        };
        edition = resolve_manifest_edition(&root, table)?;

        if let Some(package) = table.get("package").and_then(toml::Value::as_table) {
            if let Some(name) = package.get("name").and_then(toml::Value::as_str) {
                package_name = name.to_string();
            }
            if let Some(autolib_value) = package.get("autolib").and_then(toml::Value::as_bool) {
                autolib = autolib_value;
            }
            if let Some(autobins_value) = package.get("autobins").and_then(toml::Value::as_bool) {
                autobins = autobins_value;
            }
        }

        if let Some(lib) = table.get("lib").and_then(toml::Value::as_table) {
            has_lib_table = true;
            lib_path = lib
                .get("path")
                .and_then(toml::Value::as_str)
                .map(str::to_string);
            lib_name = lib
                .get("name")
                .and_then(toml::Value::as_str)
                .map(str::to_string);
        }

        if let Some(bins) = table.get("bin").and_then(toml::Value::as_array) {
            for bin in bins {
                let Some(bin_table) = bin.as_table() else {
                    return Err(format!(
                        "Cargo manifest {} has a non-table [[bin]] entry",
                        manifest_path.display()
                    ));
                };
                let name = bin_table
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .unwrap_or("bin")
                    .to_string();
                let path = bin_table
                    .get("path")
                    .and_then(toml::Value::as_str)
                    .map(str::to_string);
                explicit_bins.push((name, path));
            }
        }
    }

    // Whether a library target exists for the legacy `src/<name>.rs`
    // fallback suppression: an explicit `[lib]` (with or without path) or
    // the implicit autolib root `src/lib.rs` (autolib defaults to true).
    // Computed before the library section moves `lib_path` out of its
    // `Option`.
    let lib_target_present =
        lib_path.is_some() || has_lib_table || (autolib && root.join("src/lib.rs").is_file());

    // Library targets: explicit [lib] wins over the implicit autolib root.
    if let Some(lib_path) = lib_path {
        let path = resolve_manifest_relative(&root, &lib_path);
        let name = lib_name.unwrap_or_else(|| {
            if package_name.is_empty() {
                "lib".to_string()
            } else {
                package_name.clone()
            }
        });
        add(&mut targets, path, CrateTargetKind::Lib, name);
    } else if has_lib_table {
        // `[lib]` present without `path`: Cargo's default is src/lib.rs.
        // Unlike the implicit autolib root, an explicit `[lib]` table makes
        // the default mandatory: a missing file is a resolution error
        // (Cargo: "can't find library ... rename file to src/lib.rs or
        // specify lib.path") (Codex R3 P1 #7).
        let path = root.join("src/lib.rs");
        if !path.is_file() {
            let name = lib_name.unwrap_or_else(|| {
                if package_name.is_empty() {
                    "lib".to_string()
                } else {
                    package_name.clone()
                }
            });
            return Err(format!(
                "can't find library `{name}` at `src/lib.rs` in {}; rename file to `src/lib.rs` or specify `[lib] path`",
                root.display()
            ));
        }
        let name = lib_name.unwrap_or_else(|| {
            if package_name.is_empty() {
                "lib".to_string()
            } else {
                package_name.clone()
            }
        });
        add(&mut targets, path, CrateTargetKind::Lib, name);
    } else if autolib {
        add(
            &mut targets,
            root.join("src/lib.rs"),
            CrateTargetKind::Lib,
            if package_name.is_empty() {
                "lib".to_string()
            } else {
                package_name.clone()
            },
        );
    }

    // Implicit package binary src/main.rs.
    if autobins {
        add(
            &mut targets,
            root.join("src/main.rs"),
            CrateTargetKind::Bin,
            if package_name.is_empty() {
                "main".to_string()
            } else {
                package_name.clone()
            },
        );

        // src/bin/*.rs and src/bin/<dir>/main.rs.
        let bin_dir = root.join("src/bin");
        if bin_dir.exists() {
            let entries = fs::read_dir(&bin_dir).map_err(|err| {
                format!(
                    "cannot read binary target directory {}: {err}",
                    bin_dir.display()
                )
            })?;
            for entry in entries {
                let entry = entry
                    .map_err(|err| format!("cannot read entry in {}: {err}", bin_dir.display()))?;
                let path = entry.path();
                // Cargo 1.95 `infer_any` (src/cargo/util/toml/targets.rs
                // ~line 744) classifies each src/bin entry with the
                // NON-FOLLOWING `DirEntry::file_type().is_dir()`: a symlink
                // at src/bin/<name> pointing at a directory is therefore NOT
                // the nested <name>/main.rs target. The flat *.rs branch keys
                // on the extension and the `add` closure's `is_file()` follows
                // a symlink to a real .rs file, matching Cargo's flat inference
                // (Codex R6 P1 #2, pinned with real cargo metadata).
                let file_type = entry
                    .file_type()
                    .map_err(|err| format!("cannot stat entry in {}: {err}", bin_dir.display()))?;
                if file_type.is_dir() {
                    let main_rs = path.join("main.rs");
                    if main_rs.is_file() {
                        let name = path.file_name().map_or_else(
                            || "bin".to_string(),
                            |s| s.to_string_lossy().into_owned(),
                        );
                        add(&mut targets, main_rs, CrateTargetKind::Bin, name);
                    }
                } else if path.extension().is_some_and(|ext| ext == "rs") && path.is_file() {
                    let stem = path
                        .file_stem()
                        .map_or_else(|| "bin".to_string(), |s| s.to_string_lossy().into_owned());
                    add(&mut targets, path, CrateTargetKind::Bin, stem);
                }
            }
        }
    }

    // Explicit [[bin]] targets (always honored, even with autobins = false).
    for (name, path) in explicit_bins {
        if let Some(rel) = path {
            add(
                &mut targets,
                resolve_manifest_relative(&root, &rel),
                CrateTargetKind::Bin,
                name,
            );
        } else {
            // Path-less explicit bin: Cargo's exact edition-aware inference
            // precedence (Codex R3 P1 #7, R4 P1 #6). The resolved path is an
            // existing file or the helper returns a hard resolution error.
            let resolved =
                resolve_pathless_bin(&root, &name, &package_name, edition, lib_target_present)?;
            add(&mut targets, resolved, CrateTargetKind::Bin, name);
        }
    }

    Ok(targets.into_values().collect())
}

/// Cargo edition family governing path-less explicit `[[bin]]` inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinEdition {
    /// Edition 2015 and the omitted-edition default (Cargo defaults to
    /// 2015): the legacy `src/<name>.rs` top-level layout is a candidate.
    Legacy2015,
    /// Editions 2018/2021/2024 (and later years): only the modern candidate
    /// set `src/main.rs` (package-named bins), `src/bin/<name>.rs` and
    /// `src/bin/<name>/main.rs` is considered; `src/<name>.rs` is ignored.
    Modern,
}

impl BinEdition {
    /// Classify a literal `package.edition` string. Cargo's default edition
    /// is 2015; the inference layout changed with edition 2018.
    fn from_edition_str(edition: &str) -> Self {
        let year = edition
            .chars()
            .take(4)
            .collect::<String>()
            .parse::<u32>()
            .unwrap_or(2015);
        if year < 2018 {
            Self::Legacy2015
        } else {
            Self::Modern
        }
    }
}

/// Read `[workspace.package].edition` from a parsed workspace manifest.
fn workspace_package_edition(table: &toml::Table) -> Option<&str> {
    table
        .get("workspace")
        .and_then(toml::Value::as_table)
        .and_then(|workspace| workspace.get("package"))
        .and_then(toml::Value::as_table)
        .and_then(|package| package.get("edition"))
        .and_then(toml::Value::as_str)
}

/// Read and parse a workspace manifest at `manifest_path`, returning its
/// `[workspace.package].edition` when present. A missing/unreadable/unparseable
/// manifest is a hard error so callers fail closed.
fn read_workspace_package_edition(manifest_path: &Path) -> Result<Option<String>, String> {
    let text = fs::read_to_string(manifest_path).map_err(|err| {
        format!(
            "cannot read workspace manifest {}: {err}",
            manifest_path.display()
        )
    })?;
    let value = toml::from_str::<toml::Value>(&text).map_err(|err| {
        format!(
            "failed to parse workspace manifest {}: {err}",
            manifest_path.display()
        )
    })?;
    Ok(value
        .as_table()
        .and_then(workspace_package_edition)
        .map(str::to_string))
}

/// Resolve a `[package] workspace = "<path>"` pointer (Cargo 1.95 honors
/// this as the workspace-root location) to its `Cargo.toml` path. A pointer
/// naming a directory gets `Cargo.toml` appended; a pointer naming a file
/// is used verbatim. Relative pointers resolve against the package's
/// absolute directory.
fn package_workspace_manifest(root: &Path, workspace_rel: &str) -> PathBuf {
    let candidate = PathBuf::from(workspace_rel);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        root.join(candidate)
    };
    if joined.is_dir() {
        joined.join("Cargo.toml")
    } else {
        joined
    }
}

/// Lexically turn a possibly-relative crate root into an absolute path
/// without resolving symlinks (so `/home` -> `/data00/home` style aliases do
/// not change the paths the caller reports). `.` components are dropped and
/// `..` components fold over the accumulated path.
fn absolutize_root(root: &Path) -> Result<PathBuf, String> {
    use std::path::Component;
    let absolute = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| format!("cannot determine the current directory: {err}"))?
            .join(root)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// Resolve the effective edition of the package manifest at `root`.
///
/// Resolution order, matching Cargo 1.95 (`src/cargo/util/toml/targets.rs`
/// and `workspace.rs`) and pinned against real `cargo metadata` (Codex R6
/// P1 #3/#4):
///   1. A literal `package.edition = "20xx"` is returned directly. A
///      `[package] workspace = "<path>"` pointer is NOT consulted for a
///      literal edition: real Cargo reports the literal (2015) even when
///      the pointer names a workspace declaring edition 2024.
///   2. An omitted (or unrecognized) `package.edition` defaults to Cargo's
///      2015. The workspace pointer is again irrelevant unless the edition
///      is explicitly inherited via `edition.workspace = true`.
///   3. Only `edition = { workspace = true }` inherits: an explicit
///      `[package] workspace` pointer names the ONE workspace manifest to
///      read; otherwise the nearest APPLICABLE `[workspace]` manifest is the
///      package's own manifest (a root package) or the first ancestor
///      `Cargo.toml` containing a `[workspace]` table that does not exclude
///      the package (an excluding ancestor with no overriding `members`
///      pattern is skipped and the walk continues outward, Codex R7 P1 #1).
///      That selected manifest's `[workspace.package].edition` is the only
///      source; if it is missing the resolution is a hard error (Cargo fails
///      with "`workspace.package.edition` was not defined" and never walks to
///      an outer workspace).
///
/// A virtual workspace manifest with no `[package]`, or a package with no
/// edition key, defaults to Cargo's 2015. An explicit
/// `edition.workspace = true` that cannot yield a readable nearest edition
/// is a hard error: silently falling back to 2015 would apply the legacy
/// path precedence and wrongly accept a modern ambiguity.
fn resolve_manifest_edition(root: &Path, table: &toml::Table) -> Result<BinEdition, String> {
    let Some(package) = table.get("package").and_then(toml::Value::as_table) else {
        // A virtual workspace manifest has no package edition.
        return Ok(BinEdition::Legacy2015);
    };

    match package.get("edition") {
        // (1) Literal edition wins outright; the package.workspace pointer
        // is irrelevant and must not be inspected (Codex R6 P1 #3).
        Some(toml::Value::String(edition)) => Ok(BinEdition::from_edition_str(edition)),
        // (2) Explicit inheritance is the only case that reads a workspace
        // manifest.
        Some(toml::Value::Table(edition_table))
            if edition_table.get("workspace") == Some(&toml::Value::Boolean(true)) =>
        {
            resolve_inherited_edition(root, table, package)
        }
        // (3) No edition key (or an unrecognized form): Cargo's 2015
        // default. A [package] workspace pointer does not change the
        // default without edition.workspace = true (Codex R6 P1 #3).
        _ => Ok(BinEdition::Legacy2015),
    }
}

/// Resolve `edition.workspace = true` to the nearest APPLICABLE workspace's
/// `[workspace.package].edition` (Codex R6 P1 #4; Codex R7 P1 #1: ancestor
/// workspaces that exclude the package via `exclude` — with `members` taking
/// precedence — are skipped and the walk continues to outer ancestors).
fn resolve_inherited_edition(
    root: &Path,
    table: &toml::Table,
    package: &toml::Table,
) -> Result<BinEdition, String> {
    // An explicit [package] workspace pointer names the ONLY manifest
    // consulted: a missing/unreadable target or one without
    // [workspace.package].edition is a hard error.
    if let Some(workspace_rel) = package.get("workspace").and_then(toml::Value::as_str) {
        let manifest_path = package_workspace_manifest(root, workspace_rel);
        let edition = read_workspace_package_edition(&manifest_path)?.ok_or_else(|| {
            format!(
                "cannot resolve edition for package at {}: [package] workspace = {workspace_rel:?} \
                 points to {} but no readable [workspace.package].edition was found there",
                root.display(),
                manifest_path.display()
            )
        })?;
        return Ok(BinEdition::from_edition_str(&edition));
    }

    // A package manifest that itself declares [workspace] is the nearest
    // workspace root (a root package whose edition is inherited).
    if table.contains_key("workspace") {
        let manifest_path = root.join("Cargo.toml");
        return edition_from_nearest_workspace(root, &manifest_path, table);
    }

    // Walk ancestors and select the nearest APPLICABLE [workspace] manifest.
    // An ancestor workspace that excludes this package (and whose `members`
    // do not claim it) is skipped so the walk continues to an outer
    // workspace, matching Cargo 1.95 workspace.rs:191 (Codex R7 P1 #1). The
    // first applicable workspace's [workspace.package].edition is the only
    // inheritance source; a missing edition there is a hard error and the
    // walk never continues to an outer workspace (Codex R6 P1 #4).
    let mut ancestor = root.parent();
    while let Some(dir) = ancestor {
        let manifest_path = dir.join("Cargo.toml");
        if let Ok(text) = fs::read_to_string(&manifest_path)
            && let Ok(value) = toml::from_str::<toml::Value>(&text)
            && let Some(ancestor_table) = value.as_table()
            && ancestor_table.contains_key("workspace")
        {
            let rel_pkg = root
                .strip_prefix(dir)
                .unwrap_or(root)
                .to_string_lossy()
                .into_owned();
            if ancestor_workspace_applies(ancestor_table, &rel_pkg) {
                return edition_from_nearest_workspace(root, &manifest_path, ancestor_table);
            }
            // This ancestor workspace excludes the package: keep walking
            // outward to an outer workspace that includes it.
        }
        ancestor = dir.parent();
    }

    Err(format!(
        "cannot resolve edition for package at {}: edition.workspace = true but no readable \
         [workspace.package].edition was found in the same manifest or an ancestor Cargo.toml",
        root.display()
    ))
}

/// Classify the edition declared by the nearest workspace manifest, failing
/// closed when that manifest lacks `[workspace.package].edition` instead of
/// walking to an outer workspace (Codex R6 P1 #4).
fn edition_from_nearest_workspace(
    root: &Path,
    workspace_manifest: &Path,
    workspace_table: &toml::Table,
) -> Result<BinEdition, String> {
    match workspace_package_edition(workspace_table) {
        Some(edition) => Ok(BinEdition::from_edition_str(edition)),
        None => Err(format!(
            "cannot resolve edition for package at {}: edition.workspace = true but the nearest \
             workspace manifest {} has no [workspace.package].edition; Cargo selects the nearest \
             workspace only and fails rather than inheriting from an outer workspace",
            root.display(),
            workspace_manifest.display()
        )),
    }
}

/// Normalize a workspace `members`/`exclude` pattern for comparison: trim
/// surrounding whitespace, strip leading `./` prefixes and trailing `/`
/// separators so `./crates/keep/` and `crates/keep` denote the same pattern
/// (Codex R7 P1 #1).
fn normalize_workspace_pattern(pattern: &str) -> String {
    let mut normalized = pattern.trim();
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest;
    }
    normalized.trim_end_matches('/').to_owned()
}

/// Whether a normalized pattern carries a glob metacharacter.
fn pattern_has_glob_meta(pattern: &str) -> bool {
    pattern.chars().any(|c| matches!(c, '*' | '?' | '['))
}

/// Match a Cargo workspace path glob against a `/`-separated relative path.
///
/// `?` matches one character except `/`; a single `*` matches zero or more
/// characters within one path component (never `/`); a run of at least two
/// `*` (`**`) matches across `/` separators; `[...]` is a character class
/// (including `[!...]`/`[^...]` negation and `a-z` ranges). A pattern without
/// metacharacters is an exact path match.
fn workspace_glob_match(pattern: &str, rel: &str) -> bool {
    /// Match a `[...]` class at the start of `class` against `text`'s first
    /// character, returning the remaining pattern/text slices on success.
    fn match_class<'c, 't>(
        class: &'c [char],
        text: &'t [char],
    ) -> Option<(&'c [char], &'t [char])> {
        let mut i = 1; // skip the opening '['
        let negated = matches!(class.get(i).copied(), Some('!' | '^'));
        if negated {
            i += 1;
        }
        // A ']' immediately after '[' (or '[!'/'[^') is a literal member.
        if matches!(class.get(i).copied(), Some(']')) {
            i += 1;
        }
        let body_start = i;
        let mut close = None;
        while i < class.len() {
            if class[i] == ']' {
                close = Some(i);
                break;
            }
            i += 1;
        }
        let close = close?;
        let body = &class[body_start..close];
        let after_class = &class[close + 1..];
        let &tc = text.first()?;
        if tc == '/' {
            return None; // classes never match a path separator
        }
        let mut matched = false;
        let mut j = 0;
        while j < body.len() {
            if j + 2 < body.len() && body[j + 1] == '-' {
                if body[j] <= tc && tc <= body[j + 2] {
                    matched = true;
                }
                j += 3;
            } else {
                if body[j] == tc {
                    matched = true;
                }
                j += 1;
            }
        }
        (matched != negated).then_some((after_class, &text[1..]))
    }

    fn rec(pat: &[char], text: &[char]) -> bool {
        let Some((&pc, rest)) = pat.split_first() else {
            return text.is_empty();
        };
        match pc {
            '*' => {
                let mut stars = 1usize;
                let mut after_stars = rest;
                while let Some((&c, r)) = after_stars.split_first() {
                    if c == '*' {
                        stars += 1;
                        after_stars = r;
                    } else {
                        break;
                    }
                }
                let crosses_separator = stars >= 2;
                // The star-run matches the empty string.
                if rec(after_stars, text) {
                    return true;
                }
                // Or consume one text character and retry the same star-run.
                if let Some((&tc, text_rest)) = text.split_first()
                    && (crosses_separator || tc != '/')
                {
                    return rec(pat, text_rest);
                }
                false
            }
            '?' => match text.split_first() {
                Some((&tc, rest_text)) if tc != '/' => rec(rest, rest_text),
                _ => false,
            },
            '[' => match match_class(pat, text) {
                Some((pat_after, text_after)) => rec(pat_after, text_after),
                None => false,
            },
            literal => match text.split_first() {
                Some((&tc, rest_text)) if tc == literal => rec(rest, rest_text),
                _ => false,
            },
        }
    }

    let pat_chars: Vec<char> = pattern.chars().collect();
    let rel_chars: Vec<char> = rel.chars().collect();
    rec(&pat_chars, &rel_chars)
}

/// Whether one workspace `members`/`exclude` entry covers the package
/// directory `rel_pkg` (relative to the workspace directory). Plain entries
/// match exactly and also cover every descendant directory, so
/// `exclude = ["sub"]` covers both `sub` and `sub/demo`; glob entries are
/// evaluated with [`workspace_glob_match`].
fn workspace_pattern_covers(pattern: &str, rel_pkg: &str) -> bool {
    let normalized = normalize_workspace_pattern(pattern);
    if normalized.is_empty() {
        return false;
    }
    if workspace_glob_match(&normalized, rel_pkg) {
        return true;
    }
    if !pattern_has_glob_meta(&normalized) {
        return rel_pkg == normalized || rel_pkg.starts_with(&format!("{normalized}/"));
    }
    false
}

/// Read the string array `workspace.<key>` (`members` or `exclude`) from a
/// parsed workspace manifest table; a missing/malformed array is empty.
fn workspace_string_array(table: &toml::Table, key: &str) -> Vec<String> {
    table
        .get("workspace")
        .and_then(toml::Value::as_table)
        .and_then(|workspace| workspace.get(key))
        .and_then(toml::Value::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Decide whether an ancestor `[workspace]` manifest is the applicable
/// nearest workspace for the package at `rel_pkg` (package dir relative to
/// the workspace dir).
///
/// This mirrors Cargo 1.95 `WorkspaceConfig::get_ws_root` ->
/// `WorkspaceRootConfig::is_excluded` (`src/cargo/core/workspace.rs:191`):
/// explicit `members` patterns take precedence over `exclude` (Cargo computes
/// `!explicit_member && excluded`). When a `members` entry covers the package
/// the workspace applies; otherwise an `exclude` hit means the package is
/// excluded and the caller must skip this workspace and continue outward;
/// with neither hit the workspace is the nearest applicable one.
fn ancestor_workspace_applies(table: &toml::Table, rel_pkg: &str) -> bool {
    let members = workspace_string_array(table, "members");
    if members
        .iter()
        .any(|pattern| workspace_pattern_covers(pattern, rel_pkg))
    {
        return true;
    }
    let exclude = workspace_string_array(table, "exclude");
    !exclude
        .iter()
        .any(|pattern| workspace_pattern_covers(pattern, rel_pkg))
}

/// Format the Cargo-style ambiguity error naming the first two candidates
/// in resolution order.
fn pathless_bin_ambiguity_error(root: &Path, name: &str, first: &str, second: &str) -> String {
    format!(
        "cannot infer path for `{name}` bin in {}: Cargo doesn't know which to use because multiple target files found at `{first}` and `{second}`",
        root.display()
    )
}

/// Resolve the default root of a path-less explicit `[[bin]]` entry using
/// Cargo 1.95's exact `target_path` + `inferred_bins` + `legacy_bin_path`
/// algorithm (`src/cargo/util/toml/targets.rs` at the `rust-1.95.0` tag).
///
/// The inferred candidate set for the requested bin `name` is computed FIRST,
/// in Cargo's matching order:
///   1. `src/main.rs` — `inferred_bins` names that entry after the PACKAGE,
///      so it matches only when `name == package_name` and the file exists;
///   2. `src/bin/<name>.rs` (the flat file stem);
///   3. `src/bin/<name>/main.rs` (the directory target name).
///
/// Candidate (3) requires `src/bin/<name>` to be a REAL directory entry:
/// Cargo builds the inferred list with the non-following
/// `DirEntry::file_type().is_dir()`, so a symlink at that path to a
/// directory is excluded even though `<link>/main.rs` resolves through the
/// link (Codex R6 P1 #2). Candidate (2) keeps a symlink to a `.rs` file
/// because the flat branch is extension-based and opens the path later.
///
/// Exactly one matching candidate is returned for EVERY edition, including
/// 2015: this is why a 2015 crate that has BOTH `src/<name>.rs` and
/// `src/bin/<name>.rs` resolves the flat `src/bin/<name>.rs` — the top-level
/// legacy file is not an inferred candidate and the legacy chain is only
/// consulted when the inferred match count is zero or at least two (Codex
/// R5 P1 #4). With zero or multiple matches, edition 2015 runs
/// [`legacy_bin_path`] in order (`src/<name>.rs` only when no library
/// target, then `src/main.rs`, then `src/bin/main.rs`) and returns the first
/// hit; otherwise Cargo's not-found (zero) or ambiguity (≥2, naming the
/// first two candidates in order) error is returned. Editions 2018+ never
/// apply the legacy chain.
///
/// The returned path is guaranteed to be an existing regular file.
fn resolve_pathless_bin(
    root: &Path,
    name: &str,
    package_name: &str,
    edition: BinEdition,
    lib_target_present: bool,
) -> Result<PathBuf, String> {
    let main_rs = root.join("src/main.rs");
    let flat = root.join("src/bin").join(format!("{name}.rs"));
    let nested_dir = root.join("src/bin").join(name);
    let nested = nested_dir.join("main.rs");

    // Ordered inferred candidates whose inferred target name equals `name`.
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
    if name == package_name && main_rs.is_file() {
        candidates.push(("src/main.rs".to_string(), main_rs));
    }
    if flat.is_file() {
        candidates.push((format!("src/bin/{name}.rs"), flat));
    }
    // Non-following directory classification mirrors Cargo's infer_any; a
    // symlinked directory must not enter the inferred candidate set.
    if nested_bin_dir_is_real_dir(root, name) && nested.is_file() {
        candidates.push((format!("src/bin/{name}/main.rs"), nested));
    }

    // Exactly one inferred match wins on every edition.
    if candidates.len() == 1 {
        return Ok(candidates.pop().expect("one candidate").1);
    }

    // Zero or multiple inferred matches: the edition-2015 legacy chain may
    // rescue the resolution (Cargo emits an "erroneously implicitly
    // accepted" warning there, but the path is what metadata reports).
    if edition == BinEdition::Legacy2015
        && let Some(legacy) = legacy_bin_path(root, name, lib_target_present)
    {
        return Ok(legacy);
    }

    if candidates.is_empty() {
        Err(format!(
            "can't find `{name}` bin in {} at `src/bin/{name}.rs` or `src/bin/{name}/main.rs`; specify [[bin]] path if the target lives elsewhere",
            root.display()
        ))
    } else {
        Err(pathless_bin_ambiguity_error(
            root,
            name,
            &candidates[0].0,
            &candidates[1].0,
        ))
    }
}

/// True when `src/bin/<name>` is a directory entry itself rather than a
/// symlink to a directory. Uses `symlink_metadata` (non-following) to mirror
/// Cargo 1.95's `DirEntry::file_type().is_dir()` classification of nested
/// bin directories (Codex R6 P1 #2). A missing path or a stat error yields
/// `false`; the subsequent `main.rs` existence check still fails closed.
fn nested_bin_dir_is_real_dir(root: &Path, name: &str) -> bool {
    fs::symlink_metadata(root.join("src/bin").join(name))
        .is_ok_and(|metadata| metadata.file_type().is_dir())
}

/// Cargo 1.95 `legacy_bin_path`: the edition-2015 fallback chain consulted
/// only when a path-less `[[bin]]` has zero or multiple inferred matches.
/// The top-level `src/<name>.rs` is suppressed when a library target exists
/// (Cargo passes `has_lib`); then `src/main.rs` and `src/bin/main.rs` are
/// tried in that order.
fn legacy_bin_path(root: &Path, name: &str, has_lib: bool) -> Option<PathBuf> {
    if !has_lib {
        let top_level = root.join("src").join(format!("{name}.rs"));
        if top_level.is_file() {
            return Some(top_level);
        }
    }
    let main_rs = root.join("src/main.rs");
    if main_rs.is_file() {
        return Some(main_rs);
    }
    let bin_main = root.join("src/bin/main.rs");
    if bin_main.is_file() {
        return Some(bin_main);
    }
    None
}

/// Convenience wrapper returning only the deduplicated root paths.
pub fn discover_crate_root_paths(root: &Path) -> Result<Vec<PathBuf>, String> {
    Ok(discover_crate_targets(root)?
        .into_iter()
        .map(|target| target.path)
        .collect())
}

/// Resolve an explicit manifest-relative target path. Paths are taken
/// verbatim relative to the manifest directory; absolute paths pass through.
fn resolve_manifest_relative(manifest_dir: &Path, rel: &str) -> PathBuf {
    let candidate = PathBuf::from(rel);
    if candidate.is_absolute() {
        candidate
    } else {
        manifest_dir.join(candidate)
    }
}

/// Determine whether an explicitly named `.rs` file is a crate root of the
/// nearest Cargo package above the path the caller supplied.
///
/// The upward `Cargo.toml` walk starts from the supplied file after LEXICAL
/// absolutization only — the file is never canonicalized before the manifest
/// walk (Codex R7 P1 #2). This matters when the supplied path is a symlink
/// that points outside the package, e.g.
/// `demo/src/bin/tool.rs -> ../../../shared/tool_impl.rs`: canonicalizing
/// first would start the walk in `shared/` and miss `demo/Cargo.toml`,
/// classifying the bin as a non-root submodule and skipping the required
/// crate-root `#![forbid(unsafe_code)]` audit. Once the nearest manifest is
/// found and its targets resolved, the supplied file is matched against each
/// resolved target by canonical identity (falling back to lexical equality
/// when a path cannot be canonicalized). This correctly classifies
/// `src/bin/tool.rs` and `src/bin/tool/main.rs` as roots (the old
/// `parent == src` heuristic did not). When no manifest exists anywhere up
/// the lexical tree, the legacy component heuristic
/// (`src/lib.rs`/`src/main.rs`) is used. A present but broken nearest
/// manifest is an error so callers fail closed.
pub fn explicit_file_is_crate_root(file: &Path) -> Result<bool, String> {
    let lexical = absolutize_root(file)?;

    let mut dir = lexical.parent().map(Path::to_path_buf);
    while let Some(current) = dir {
        let manifest = current.join("Cargo.toml");
        if manifest.is_file() {
            let targets = discover_crate_targets(&current)?;
            let supplied_canonical = fs::canonicalize(&lexical).ok();
            for target in targets {
                let target_canonical = fs::canonicalize(&target.path).ok();
                let same_root = match (supplied_canonical.as_deref(), target_canonical.as_deref()) {
                    (Some(supplied), Some(resolved)) => supplied == resolved,
                    // Canonicalization unavailable (e.g. a target path that
                    // no longer exists): compare the lexical absolute paths.
                    _ => {
                        lexical == target.path
                            || absolutize_root(&target.path)
                                .is_ok_and(|resolved| resolved == lexical)
                    }
                };
                if same_root {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        dir = current.parent().map(Path::to_path_buf);
    }

    let is_legacy_root = lexical
        .file_name()
        .is_some_and(|name| name == "lib.rs" || name == "main.rs")
        && lexical
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|dir_name| dir_name == "src");
    Ok(is_legacy_root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "spawn-gate-cargo-targets-{prefix}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write(root: &Path, rel: &str, content: &[u8]) {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("parent dirs");
        }
        fs::write(full, content).expect("write file");
    }

    fn paths(root: &Path) -> Vec<String> {
        discover_crate_root_paths(root)
            .expect("discover")
            .into_iter()
            .map(|p| p.strip_prefix(root).unwrap_or(&p).display().to_string())
            .collect()
    }

    #[test]
    fn discovers_flat_and_nested_bin_layouts_and_default_roots() {
        let tmp = TempDir::new("layouts");
        let crate_dir = tmp.path().join("demo");
        write(
            &crate_dir,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        );
        write(&crate_dir, "src/lib.rs", b"pub fn x() {}\n");
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/tool.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/nested/main.rs", b"fn main() {}\n");
        // A non-Rust file in src/bin is not a target.
        write(&crate_dir, "src/bin/README.txt", b"notes\n");
        // A directory under src/bin without main.rs is not a target.
        write(&crate_dir, "src/bin/empty/helper.rs", b"pub fn h() {}\n");

        let mut found = paths(&crate_dir);
        found.sort();
        assert_eq!(
            found,
            vec![
                "src/bin/nested/main.rs".to_string(),
                "src/bin/tool.rs".to_string(),
                "src/lib.rs".to_string(),
                "src/main.rs".to_string(),
            ]
        );
    }

    #[test]
    fn explicit_custom_lib_and_bin_paths_are_discovered_and_deduped() {
        let tmp = TempDir::new("explicit");
        let crate_dir = tmp.path().join("demo");
        write(
            &crate_dir,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n\
              [lib]\npath = \"src/custom_lib.rs\"\n\n\
              [[bin]]\nname = \"tool\"\npath = \"src/bin/tool.rs\"\n",
        );
        write(&crate_dir, "src/lib.rs", b"pub fn x() {}\n");
        write(&crate_dir, "src/custom_lib.rs", b"pub fn c() {}\n");
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/tool.rs", b"fn main() {}\n");

        let targets = discover_crate_targets(&crate_dir).expect("discover");
        let rel: Vec<String> = targets
            .iter()
            .map(|t| {
                t.path
                    .strip_prefix(&crate_dir)
                    .unwrap_or(&t.path)
                    .display()
                    .to_string()
            })
            .collect();
        assert!(rel.contains(&"src/custom_lib.rs".to_string()));
        // An explicit [lib] path REPLACES the implicit src/lib.rs target
        // (verified against `cargo metadata` target discovery).
        assert!(
            !rel.contains(&"src/lib.rs".to_string()),
            "explicit [lib] path must suppress the implicit lib root: {rel:?}"
        );
        assert!(rel.contains(&"src/bin/tool.rs".to_string()));
        // Explicit [[bin]] entries are additive with auto-discovery: the
        // package src/main.rs and the nested bin are still present.
        assert!(rel.contains(&"src/main.rs".to_string()));
        // The explicit bin and the flat auto-bin are the same path: once.
        assert_eq!(
            targets
                .iter()
                .filter(|t| t.path.ends_with("src/bin/tool.rs"))
                .count(),
            1
        );
        let tool = targets
            .iter()
            .find(|t| t.path.ends_with("src/bin/tool.rs"))
            .expect("tool target");
        assert_eq!(tool.kind, CrateTargetKind::Bin);
        assert_eq!(tool.name, "tool");
    }

    #[test]
    fn autolib_and_autobins_false_suppress_implicit_layout() {
        let tmp = TempDir::new("auto-off");
        let crate_dir = tmp.path().join("demo");
        write(
            &crate_dir,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nautolib = false\nautobins = false\n\n\
              [[bin]]\nname = \"explicit\"\npath = \"tools/explicit.rs\"\n",
        );
        write(&crate_dir, "src/lib.rs", b"pub fn x() {}\n");
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/tool.rs", b"fn main() {}\n");
        write(&crate_dir, "tools/explicit.rs", b"fn main() {}\n");

        let found = paths(&crate_dir);
        assert_eq!(found, vec!["tools/explicit.rs".to_string()]);
    }

    #[test]
    fn malformed_manifest_is_an_error() {
        let tmp = TempDir::new("broken-toml");
        let crate_dir = tmp.path().join("demo");
        write(
            &crate_dir,
            "Cargo.toml",
            b"[package]\nname = \"broken\"\nthis = = not toml\n",
        );
        write(&crate_dir, "src/lib.rs", b"pub fn x() {}\n");
        let err = discover_crate_targets(&crate_dir).expect_err("malformed manifest must error");
        assert!(err.contains("failed to parse Cargo manifest"), "{err}");
        assert!(err.contains("Cargo.toml"), "{err}");
    }

    #[test]
    fn missing_manifest_falls_back_to_layout() {
        let tmp = TempDir::new("no-manifest");
        let crate_dir = tmp.path().join("scratch");
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");
        let found = paths(&crate_dir);
        assert_eq!(found, vec!["src/main.rs".to_string()]);
    }

    #[test]
    fn non_directory_root_is_an_error() {
        let tmp = TempDir::new("not-dir");
        let file = tmp.path().join("not-a-dir");
        fs::write(&file, b"x").unwrap();
        let err = discover_crate_targets(&file).expect_err("file root must error");
        assert!(err.contains("not a directory"), "{err}");
    }

    #[test]
    fn explicit_file_membership_classifies_bin_layouts_as_roots() {
        let tmp = TempDir::new("membership");
        let crate_dir = tmp.path().join("demo");
        write(
            &crate_dir,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        );
        write(&crate_dir, "src/lib.rs", b"#![forbid(unsafe_code)]\n");
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/tool.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/nested/main.rs", b"fn main() {}\n");
        write(&crate_dir, "src/module.rs", b"pub fn m() {}\n");
        write(&crate_dir, "src/bin/tool/helper.rs", b"pub fn h() {}\n");

        assert!(explicit_file_is_crate_root(&crate_dir.join("src/lib.rs")).unwrap());
        assert!(explicit_file_is_crate_root(&crate_dir.join("src/main.rs")).unwrap());
        assert!(explicit_file_is_crate_root(&crate_dir.join("src/bin/tool.rs")).unwrap());
        assert!(explicit_file_is_crate_root(&crate_dir.join("src/bin/nested/main.rs")).unwrap());
        assert!(
            !explicit_file_is_crate_root(&crate_dir.join("src/module.rs")).unwrap(),
            "ordinary module is not a crate root"
        );
        assert!(
            !explicit_file_is_crate_root(&crate_dir.join("src/bin/tool/helper.rs")).unwrap(),
            "non-root file inside a bin directory is a submodule"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_root_file_membership_resolves() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new("symlink-member");
        let crate_dir = tmp.path().join("demo");
        write(
            &crate_dir,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        );
        write(&crate_dir, "src/real_main.rs", b"fn main() {}\n");
        symlink(
            crate_dir.join("src/real_main.rs"),
            crate_dir.join("src/main.rs"),
        )
        .expect("symlink main.rs");
        assert!(explicit_file_is_crate_root(&crate_dir.join("src/main.rs")).unwrap());
    }

    const PATHLESS_PKG_BIN_TOML: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\
         autobins = false\n\n[[bin]]\nname = \"demo\"\n";

    #[test]
    fn pathless_package_named_bin_autobins_false_resolves_src_main() {
        // Codex R3 P1 #7 core case: autobins=false suppresses the implicit
        // src/main.rs branch, but a path-less explicit [[bin]] whose name
        // equals the package name must still resolve to src/main.rs with
        // Cargo precedence.
        let tmp = TempDir::new("p7-main-only");
        let crate_dir = tmp.path().join("demo");
        write(&crate_dir, "Cargo.toml", PATHLESS_PKG_BIN_TOML.as_bytes());
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");

        let targets = discover_crate_targets(&crate_dir).expect("pathless pkg bin resolves");
        let bins: Vec<&CrateTarget> = targets
            .iter()
            .filter(|t| t.kind == CrateTargetKind::Bin)
            .collect();
        assert_eq!(bins.len(), 1, "exactly one bin target: {targets:?}");
        assert!(
            bins[0].path.ends_with("src/main.rs"),
            "must resolve src/main.rs, got {}",
            bins[0].path.display()
        );
        assert_eq!(bins[0].name, "demo");

        // File mode classifies the same src/main.rs as a crate root.
        assert!(
            explicit_file_is_crate_root(&crate_dir.join("src/main.rs")).expect("file mode"),
            "src/main.rs must be a crate root in explicit-file mode"
        );
    }

    const PATHLESS_PKG_BIN_TOML_2024: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\nautobins = false\n\n[[bin]]\nname = \"demo\"\n";

    #[test]
    fn pathless_modern_edition_main_wins_over_layouts_is_ambiguous() {
        // Codex R4 P1 #6: under a modern edition (2018+), `src/main.rs` is
        // only the FIRST candidate of the ordered modern set, not an
        // unconditional winner. With main + flat + nested all present,
        // Cargo 1.95 reports the ambiguity naming the first two candidates
        // in order (`src/main.rs` and `src/bin/demo.rs`). The old test
        // pinned the buggy unconditional main-wins for every edition.
        let tmp = TempDir::new("p7-modern-main-all");
        let crate_dir = tmp.path().join("demo");
        write(
            &crate_dir,
            "Cargo.toml",
            PATHLESS_PKG_BIN_TOML_2024.as_bytes(),
        );
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/demo.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/demo/main.rs", b"fn main() {}\n");

        let err = discover_crate_targets(&crate_dir)
            .expect_err("modern main + bin layouts must be ambiguous");
        assert!(err.contains("cannot infer path for `demo` bin"), "{err}");
        assert!(
            err.contains("`src/main.rs`"),
            "first candidate must be main: {err}"
        );
        assert!(
            err.contains("`src/bin/demo.rs`"),
            "second candidate must be the flat layout: {err}"
        );
        assert!(
            !err.contains("src/bin/demo/main.rs` and"),
            "the error names only the first two candidates: {err}"
        );
    }

    #[test]
    fn pathless_modern_main_plus_flat_ambiguous_in_both_modes() {
        // The exact Cargo 1.95 main+flat ambiguity, propagated by both
        // directory discovery and explicit-file classification.
        let tmp = TempDir::new("p7-modern-main-flat");
        let crate_dir = tmp.path().join("demo");
        write(
            &crate_dir,
            "Cargo.toml",
            PATHLESS_PKG_BIN_TOML_2024.as_bytes(),
        );
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/demo.rs", b"fn main() {}\n");

        let err = discover_crate_targets(&crate_dir)
            .expect_err("main + flat is ambiguous in directory mode");
        assert!(err.contains("cannot infer path for `demo` bin"), "{err}");
        assert!(err.contains("`src/main.rs` and `src/bin/demo.rs`"), "{err}");

        let file_err = explicit_file_is_crate_root(&crate_dir.join("src/bin/demo.rs"))
            .expect_err("ambiguity must propagate in explicit-file mode");
        assert!(
            file_err.contains("cannot infer path for `demo` bin")
                && file_err.contains("`src/main.rs` and `src/bin/demo.rs`"),
            "file mode must surface the same edition-aware ambiguity: {file_err}"
        );

        // A modern crate with ONLY src/main.rs (package-named) resolves it.
        let only_main = TempDir::new("p7-modern-main-only");
        let only_main_dir = only_main.path().join("demo");
        write(
            &only_main_dir,
            "Cargo.toml",
            PATHLESS_PKG_BIN_TOML_2024.as_bytes(),
        );
        write(&only_main_dir, "src/main.rs", b"fn main() {}\n");
        let targets = discover_crate_targets(&only_main_dir).expect("modern main-only resolves");
        assert!(
            targets
                .iter()
                .any(|t| t.kind == CrateTargetKind::Bin && t.path.ends_with("src/main.rs")),
            "modern main-only must resolve src/main.rs: {targets:?}"
        );
    }

    #[test]
    fn pathless_legacy_all_layouts_resolve_top_level_via_legacy_chain() {
        // Codex R5 P1 #4 CORRECTION of the former
        // `pathless_legacy_edition_main_wins_over_all_layouts` expectation,
        // which pinned the old legacy-first bug. With M+T+F+N all present
        // under edition 2015 there are THREE inferred candidates
        // (`src/main.rs`, `src/bin/demo.rs`, `src/bin/demo/main.rs`); the
        // exactly-one rule does not fire, so the edition-2015
        // `legacy_bin_path` chain runs and its first hit is the top-level
        // `src/demo.rs` (no library target). Pinned against real Cargo
        // 1.95 `cargo metadata` (matrix case H_MTFN_2015 -> src/demo.rs;
        // Cargo additionally emits an "erroneously implicitly accepted"
        // warning). Only that one bin target exists because autobins=false.
        let toml = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2015\"\nautobins = false\n\n[[bin]]\nname = \"demo\"\n";
        let tmp = TempDir::new("r5-legacy-all-four");
        let crate_dir = tmp.path().join("demo");
        write(&crate_dir, "Cargo.toml", toml.as_bytes());
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");
        write(&crate_dir, "src/demo.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/demo.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/demo/main.rs", b"fn main() {}\n");

        let targets = discover_crate_targets(&crate_dir).expect("legacy chain resolves");
        let bins: Vec<&CrateTarget> = targets
            .iter()
            .filter(|t| t.kind == CrateTargetKind::Bin)
            .collect();
        assert_eq!(
            bins.len(),
            1,
            "only the legacy-chain-resolved bin target: {targets:?}"
        );
        assert!(
            bins[0].path.ends_with("src/demo.rs"),
            "M+T+F+N 2015 must resolve the top-level src/demo.rs via the legacy chain: {}",
            bins[0].path.display()
        );
        assert!(
            explicit_file_is_crate_root(&crate_dir.join("src/demo.rs")).expect("file mode"),
            "src/demo.rs is the resolved crate root in explicit-file mode"
        );
        assert!(
            !explicit_file_is_crate_root(&crate_dir.join("src/main.rs")).expect("file mode"),
            "src/main.rs is NOT the resolved root when the legacy chain picks src/demo.rs"
        );
        assert!(
            !explicit_file_is_crate_root(&crate_dir.join("src/bin/demo.rs")).expect("file mode"),
            "src/bin/demo.rs is NOT the resolved root in the multi-match legacy case"
        );
        assert!(
            !explicit_file_is_crate_root(&crate_dir.join("src/bin/demo/main.rs"))
                .expect("file mode"),
            "src/bin/demo/main.rs is NOT the resolved root in the multi-match legacy case"
        );
    }

    /// Build a path-less package-named `[[bin]]` crate with the given
    /// edition line (`""` for the omitted-edition 2015 default) and the
    /// listed relative Rust files. Returns the temp dir (kept alive by the
    /// caller) and the crate directory.
    fn r5_build_bin_case(prefix: &str, edition_line: &str, files: &[&str]) -> (TempDir, PathBuf) {
        let tmp = TempDir::new(prefix);
        let crate_dir = tmp.path().join("demo");
        let toml = format!(
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n{edition_line}\
             autobins = false\n\n[[bin]]\nname = \"demo\"\n"
        );
        write(&crate_dir, "Cargo.toml", toml.as_bytes());
        for rel in files {
            write(&crate_dir, rel, b"fn main() {}\n");
        }
        (tmp, crate_dir)
    }

    #[test]
    fn r5_pathless_tf_both_infers_flat_bin_in_both_modes() {
        // Codex R5 P1 #4 headline case: BOTH the legacy top-level
        // `src/demo.rs` (T) and the inferred flat `src/bin/demo.rs` (F)
        // exist under edition 2015 with no lib. The inferred candidate set
        // has exactly ONE match (F; T is not an inferred candidate), so the
        // exactly-one rule returns F for EVERY edition. Real Cargo 1.95
        // matrix: a_A_TF_2015, m_A_TF_omit and p_A_TF_2024 all report
        // src/bin/demo.rs. The old legacy-first code wrongly returned T.
        for (label, edition_line) in [
            ("2015", "edition = \"2015\"\n"),
            ("omit", ""),
            ("2024", "edition = \"2024\"\n"),
        ] {
            let (_tmp, crate_dir) = r5_build_bin_case(
                &format!("r5-tf-both-{label}"),
                edition_line,
                &["src/demo.rs", "src/bin/demo.rs"],
            );

            assert_eq!(
                paths(&crate_dir),
                vec!["src/bin/demo.rs".to_string()],
                "TF-both edition {label}: directory mode must select the flat inferred bin"
            );
            assert!(
                explicit_file_is_crate_root(&crate_dir.join("src/bin/demo.rs"))
                    .unwrap_or_else(|e| panic!("TF-both {label} file mode F: {e}")),
                "TF-both edition {label}: src/bin/demo.rs must be a crate root"
            );
            assert!(
                !explicit_file_is_crate_root(&crate_dir.join("src/demo.rs"))
                    .unwrap_or_else(|e| panic!("TF-both {label} file mode T: {e}")),
                "TF-both edition {label}: the legacy top-level file must NOT be the root"
            );
        }
    }

    #[test]
    fn r5_pathless_t_only_uses_legacy_top_or_modern_not_found() {
        // T-only (`src/demo.rs`, no inferred bin candidates): edition 2015
        // / omitted default runs the legacy chain and returns T in both
        // modes (Cargo matrix b_T_only_2015 / o_T_only_omit); edition 2024
        // never applies the legacy chain and errors not-found
        // (r_T_only_2024).
        for (label, edition_line) in [("2015", "edition = \"2015\"\n"), ("omit", "")] {
            let (_tmp, crate_dir) = r5_build_bin_case(
                &format!("r5-t-only-{label}"),
                edition_line,
                &["src/demo.rs"],
            );
            assert_eq!(
                paths(&crate_dir),
                vec!["src/demo.rs".to_string()],
                "T-only edition {label}: directory mode must resolve src/demo.rs"
            );
            assert!(
                explicit_file_is_crate_root(&crate_dir.join("src/demo.rs"))
                    .unwrap_or_else(|e| panic!("T-only {label} file mode: {e}")),
                "T-only edition {label}: src/demo.rs must be a crate root"
            );
        }

        let (_tmp, modern_dir) =
            r5_build_bin_case("r5-t-only-2024", "edition = \"2024\"\n", &["src/demo.rs"]);
        let err = discover_crate_targets(&modern_dir)
            .expect_err("edition 2024 with only the legacy top layout must be not-found");
        assert!(err.contains("can't find `demo` bin"), "{err}");
        assert!(err.contains("src/bin/demo.rs"), "{err}");
    }

    #[test]
    fn r5_pathless_multi_match_legacy_chain_table() {
        // Codex R5 P1 #4 mandated parametrization of the zero/multi-match
        // edition-2015 legacy chain, each row pinned to real Cargo 1.95
        // metadata:
        //   MF          (main + flat)            -> src/main.rs
        //   MFT no-lib  (main + top + flat)      -> src/demo.rs
        //   MFL + lib   (main + top + flat+lib)  -> src/main.rs (top suppressed)
        //   B-only      (src/bin/main.rs)        -> src/bin/main.rs
        //   FN          (flat + nested)          -> ambiguity naming F then N
        type Row = (
            &'static str,
            &'static [&'static str],
            Option<&'static str>,
            Option<&'static str>,
        );
        let rows: &[Row] = &[
            (
                "MF",
                &["src/main.rs", "src/bin/demo.rs"],
                Some("src/main.rs"),
                None,
            ),
            (
                "MFT-no-lib",
                &["src/main.rs", "src/demo.rs", "src/bin/demo.rs"],
                Some("src/demo.rs"),
                None,
            ),
            (
                "MFL-with-lib",
                &[
                    "src/main.rs",
                    "src/demo.rs",
                    "src/lib.rs",
                    "src/bin/demo.rs",
                ],
                Some("src/main.rs"),
                None,
            ),
            (
                "B-only-bin-main",
                &["src/bin/main.rs"],
                Some("src/bin/main.rs"),
                None,
            ),
            (
                "FN-ambiguity",
                &["src/bin/demo.rs", "src/bin/demo/main.rs"],
                None,
                Some("`src/bin/demo.rs` and `src/bin/demo/main.rs`"),
            ),
        ];

        for (tag, files, want_path, want_err) in rows {
            let (_tmp, crate_dir) =
                r5_build_bin_case(&format!("r5-chain-{tag}"), "edition = \"2015\"\n", files);
            match (want_path, want_err) {
                (Some(suffix), None) => {
                    let targets = discover_crate_targets(&crate_dir)
                        .unwrap_or_else(|e| panic!("{tag}: expected resolution, got {e}"));
                    let bins: Vec<&CrateTarget> = targets
                        .iter()
                        .filter(|t| t.kind == CrateTargetKind::Bin)
                        .collect();
                    assert_eq!(bins.len(), 1, "{tag}: exactly one bin target: {targets:?}");
                    assert!(
                        bins[0].path.ends_with(suffix),
                        "{tag}: expected {suffix}, got {}",
                        bins[0].path.display()
                    );
                    assert!(
                        explicit_file_is_crate_root(&crate_dir.join(suffix))
                            .unwrap_or_else(|e| panic!("{tag} explicit-file mode: {e}")),
                        "{tag}: {suffix} must classify as a crate root"
                    );
                }
                (None, Some(fragment)) => {
                    let err = discover_crate_targets(&crate_dir)
                        .expect_err(&format!("{tag}: expected ambiguity error"));
                    assert!(
                        err.contains(fragment),
                        "{tag}: error {err:?} does not contain {fragment:?}"
                    );
                }
                _ => panic!("{tag}: malformed table row"),
            }
        }
    }

    #[test]
    fn r5_absolutize_root_lexically_normalizes_without_symlinks() {
        // Codex R5 P1 #5: `--crate-root .` must become an absolute path so
        // the ancestor workspace walk works; normalization is lexical only.
        let cwd = std::env::current_dir().expect("current dir");
        assert_eq!(absolutize_root(Path::new(".")).expect("dot root"), cwd);
        assert_eq!(
            absolutize_root(Path::new("./a/../b")).expect("fold"),
            cwd.join("b")
        );
        assert_eq!(
            absolutize_root(Path::new("a/../../b")).expect("parent fold"),
            cwd.parent().expect("cwd has parent").join("b")
        );
        // Absolute paths pass through with lexical normalization.
        let absolute = cwd.join("x/../y");
        assert_eq!(absolutize_root(&absolute).expect("absolute"), cwd.join("y"));
    }

    #[test]
    fn r5_edition_workspace_pointer_and_orphan_fail_closed() {
        // Codex R5 P1 #5 unit coverage for the edition resolution layer.
        // Codex R6 P1 #3 corrected the precedence: a LITERAL or OMITTED
        // edition wins over a [package] workspace pointer; only
        // `edition.workspace = true` consults a workspace manifest. Cases
        // (a) and (d) still cover inherited-edition fail-closed behavior;
        // (b)/(c) were rewritten for the corrected ordering.

        // (a) Explicit `edition.workspace = true` together with
        // [package] workspace = "../custom-ws" is honored via the pointer
        // FIRST in the inheritance path: the pointed manifest declares
        // edition 2024, so an MF layout is the modern ambiguity.
        let pointer_modern = TempDir::new("r5-pkg-ws-pointer-2024");
        let p_root = pointer_modern.path();
        write(
            p_root,
            "custom-ws/Cargo.toml",
            b"[workspace]\nmembers = []\n\n[workspace.package]\nedition = \"2024\"\n",
        );
        let member = p_root.join("pkg");
        write(
            &member,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition.workspace = true\nworkspace = \"../custom-ws\"\nautobins = false\n\n[[bin]]\nname = \"demo\"\n",
        );
        write(&member, "src/main.rs", b"fn main() {}\n");
        write(&member, "src/bin/demo.rs", b"fn main() {}\n");
        let err = discover_crate_targets(&member)
            .expect_err("package.workspace pointer to edition 2024 must yield modern ambiguity");
        assert!(err.contains("`src/main.rs` and `src/bin/demo.rs`"), "{err}");

        // (b) Codex R6 P1 #3: an OMITTED edition defaults to 2015 and the
        // [package] workspace pointer is NOT consulted at all. The pointer
        // target is readable but has no [workspace.package].edition; that
        // must be irrelevant. With only src/main.rs and a package-named
        // path-less bin, the 2015 default resolves src/main.rs exactly.
        let pointer_no_ed = TempDir::new("r6-omitted-edition-ignores-pointer-no-ed");
        let n_root = pointer_no_ed.path();
        write(
            n_root,
            "custom-ws/Cargo.toml",
            b"[workspace]\nmembers = []\n",
        );
        let member_no_ed = n_root.join("pkg");
        write(
            &member_no_ed,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nworkspace = \"../custom-ws\"\nautobins = false\n\n[[bin]]\nname = \"demo\"\n",
        );
        write(&member_no_ed, "src/main.rs", b"fn main() {}\n");
        assert_eq!(
            paths(&member_no_ed),
            vec!["src/main.rs".to_string()],
            "omitted edition must default to 2015 and ignore the workspace pointer"
        );

        // (c) A DANGLING [package] workspace pointer with an omitted edition
        // is likewise never opened: the crate resolves on the 2015 default
        // instead of propagating a missing-manifest read error.
        let pointer_missing = TempDir::new("r6-omitted-edition-ignores-pointer-missing");
        let member_missing = pointer_missing.path().join("pkg");
        write(
            &member_missing,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nworkspace = \"../does-not-exist-ws\"\nautobins = false\n\n[[bin]]\nname = \"demo\"\n",
        );
        write(&member_missing, "src/main.rs", b"fn main() {}\n");
        assert_eq!(
            paths(&member_missing),
            vec!["src/main.rs".to_string()],
            "a missing pointer target must not be read when edition is omitted"
        );

        // (d) Orphan crate with edition.workspace = true and no workspace
        // manifest in the same file or any ancestor: explicit hard error.
        let orphan = TempDir::new("r5-orphan-edition-workspace");
        let orphan_dir = orphan.path().join("orphan");
        write(
            &orphan_dir,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition.workspace = true\nautobins = false\n\n[[bin]]\nname = \"demo\"\n",
        );
        write(&orphan_dir, "src/main.rs", b"fn main() {}\n");
        let err = discover_crate_targets(&orphan_dir)
            .expect_err("orphan edition.workspace=true must fail closed");
        assert!(
            err.contains("edition.workspace = true but no readable [workspace.package].edition"),
            "{err}"
        );
    }

    #[test]
    fn pathless_legacy_top_level_demo_rs_resolves_without_lib() {
        // Codex R4 P1 #6 required case: edition 2015 (and the omitted
        // edition default) with the legacy top-level `src/demo.rs` layout
        // and no library target resolves it in both modes.
        for edition_line in ["edition = \"2015\"\n", ""] {
            let tag = if edition_line.is_empty() {
                "p7-legacy-top-omitted"
            } else {
                "p7-legacy-top-2015"
            };
            let tmp = TempDir::new(tag);
            let crate_dir = tmp.path().join("demo");
            let toml = format!(
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n{edition_line}autobins = false\n\n[[bin]]\nname = \"demo\"\n"
            );
            write(&crate_dir, "Cargo.toml", toml.as_bytes());
            write(&crate_dir, "src/demo.rs", b"fn main() {}\n");

            let targets = discover_crate_targets(&crate_dir).expect("legacy top resolves");
            assert!(
                targets
                    .iter()
                    .any(|t| t.kind == CrateTargetKind::Bin && t.path.ends_with("src/demo.rs")),
                "edition line {edition_line:?} must resolve src/demo.rs: {targets:?}"
            );
            assert!(
                explicit_file_is_crate_root(&crate_dir.join("src/demo.rs")).expect("file mode"),
                "src/demo.rs must be a crate root in explicit-file mode"
            );
        }

        // A library target suppresses the legacy top-level fallback: with
        // the implicit autolib src/lib.rs (default autolib=true) the same
        // src/demo.rs is not a bin candidate and the resolver reports
        // not-found for the src/bin spellings.
        let with_lib = TempDir::new("p7-legacy-top-with-lib");
        let with_lib_dir = with_lib.path().join("demo");
        write(
            &with_lib_dir,
            "Cargo.toml",
            PATHLESS_PKG_BIN_TOML.as_bytes(),
        );
        write(&with_lib_dir, "src/demo.rs", b"fn main() {}\n");
        write(&with_lib_dir, "src/lib.rs", b"pub fn x() {}\n");
        let err = discover_crate_targets(&with_lib_dir)
            .expect_err("legacy top is suppressed when a lib target exists");
        assert!(err.contains("can't find `demo` bin"), "{err}");
        assert!(err.contains("src/bin/demo.rs"), "{err}");

        // `autolib = false` with src/lib.rs present removes the implicit
        // lib target, so the top-level layout resolves again.
        let autolib_off = TempDir::new("p7-legacy-top-autolib-off");
        let autolib_off_dir = autolib_off.path().join("demo");
        let toml = b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2015\"\nautolib = false\nautobins = false\n\n[[bin]]\nname = \"demo\"\n";
        write(&autolib_off_dir, "Cargo.toml", toml);
        write(&autolib_off_dir, "src/demo.rs", b"fn main() {}\n");
        write(&autolib_off_dir, "src/lib.rs", b"pub fn x() {}\n");
        assert_eq!(paths(&autolib_off_dir), vec!["src/demo.rs".to_string()]);
    }

    #[test]
    fn pathless_edition_workspace_inheritance_is_resolved() {
        // Codex R4 P1 #6 recommended case: `edition.workspace = true`
        // inherits from the same-file [workspace.package] (root package +
        // workspace manifest) or the nearest ancestor workspace Cargo.toml.
        // Inherited 2024 keeps the modern ambiguity; inherited 2015 keeps
        // the legacy top-level fallback.

        // (w1) Same-file workspace.package edition = 2024.
        let same_file = TempDir::new("p7-ws-same-file");
        let root_pkg = same_file.path().join("demo");
        write(
            &root_pkg,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition.workspace = true\nautobins = false\n\n\
              [workspace]\nmembers = []\n\n[workspace.package]\nedition = \"2024\"\n\n[[bin]]\nname = \"demo\"\n",
        );
        write(&root_pkg, "src/main.rs", b"fn main() {}\n");
        write(&root_pkg, "src/bin/demo.rs", b"fn main() {}\n");
        let err = discover_crate_targets(&root_pkg)
            .expect_err("same-file inherited 2024 must use modern ambiguity");
        assert!(err.contains("cannot infer path for `demo` bin"), "{err}");
        assert!(err.contains("`src/main.rs` and `src/bin/demo.rs`"), "{err}");

        // (w2) Parent workspace at <tmp>/ws with edition 2024; member crate
        // at ws/crates/demo.
        let parent_modern = TempDir::new("p7-ws-parent-2024");
        let ws_root = parent_modern.path().join("ws");
        write(
            &ws_root,
            "Cargo.toml",
            b"[workspace]\nmembers = [\"crates/demo\"]\n\n[workspace.package]\nedition = \"2024\"\nversion = \"0.1.0\"\n",
        );
        let member = ws_root.join("crates/demo");
        write(
            &member,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nedition.workspace = true\nversion.workspace = true\nautobins = false\n\n[[bin]]\nname = \"demo\"\n",
        );
        write(&member, "src/main.rs", b"fn main() {}\n");
        write(&member, "src/bin/demo.rs", b"fn main() {}\n");
        let err = discover_crate_targets(&member)
            .expect_err("parent inherited 2024 must use modern ambiguity");
        assert!(err.contains("`src/main.rs` and `src/bin/demo.rs`"), "{err}");

        // (w3) Parent workspace edition = 2015 with the legacy top layout.
        let parent_legacy = TempDir::new("p7-ws-parent-2015");
        let ws15 = parent_legacy.path().join("ws");
        write(
            &ws15,
            "Cargo.toml",
            b"[workspace]\nmembers = [\"crates/demo\"]\n\n[workspace.package]\nedition = \"2015\"\n",
        );
        let member15 = ws15.join("crates/demo");
        write(
            &member15,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nedition.workspace = true\nautobins = false\n\n[[bin]]\nname = \"demo\"\n",
        );
        write(&member15, "src/demo.rs", b"fn main() {}\n");
        assert_eq!(paths(&member15), vec!["src/demo.rs".to_string()]);
    }

    #[test]
    fn pathless_package_named_bin_falls_back_to_flat_and_nested() {
        // Cargo matrix E/F: no src/main.rs -> exactly one bin layout wins.
        let flat_tmp = TempDir::new("p7-flat");
        let flat_dir = flat_tmp.path().join("demo");
        write(&flat_dir, "Cargo.toml", PATHLESS_PKG_BIN_TOML.as_bytes());
        write(&flat_dir, "src/bin/demo.rs", b"fn main() {}\n");
        assert_eq!(paths(&flat_dir), vec!["src/bin/demo.rs".to_string()]);

        let nested_tmp = TempDir::new("p7-nested");
        let nested_dir = nested_tmp.path().join("demo");
        write(&nested_dir, "Cargo.toml", PATHLESS_PKG_BIN_TOML.as_bytes());
        write(&nested_dir, "src/bin/demo/main.rs", b"fn main() {}\n");
        assert_eq!(paths(&nested_dir), vec!["src/bin/demo/main.rs".to_string()]);
    }

    #[test]
    fn pathless_bin_ambiguous_flat_and_nested_is_error_in_both_modes() {
        // Cargo matrix D/J: both candidates present -> hard resolution error.
        let tmp = TempDir::new("p7-ambiguous");
        let crate_dir = tmp.path().join("demo");
        write(&crate_dir, "Cargo.toml", PATHLESS_PKG_BIN_TOML.as_bytes());
        write(&crate_dir, "src/bin/demo.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/demo/main.rs", b"fn main() {}\n");

        let err = discover_crate_targets(&crate_dir)
            .expect_err("ambiguous pathless bin must error in directory mode");
        assert!(err.contains("cannot infer path for `demo` bin"), "{err}");
        assert!(err.contains("src/bin/demo.rs"), "{err}");
        assert!(err.contains("src/bin/demo/main.rs"), "{err}");

        // File mode reaches the same resolver through the nearest manifest
        // and must propagate the error instead of classifying the file.
        let file_err = explicit_file_is_crate_root(&crate_dir.join("src/bin/demo.rs"))
            .expect_err("ambiguity must propagate in explicit-file mode");
        assert!(
            file_err.contains("cannot infer path for `demo` bin"),
            "{file_err}"
        );
    }

    #[test]
    fn pathless_bin_without_any_candidate_is_error() {
        // Cargo matrix G/K: zero candidates -> not-found resolution error.
        let tmp = TempDir::new("p7-none");
        let crate_dir = tmp.path().join("demo");
        write(&crate_dir, "Cargo.toml", PATHLESS_PKG_BIN_TOML.as_bytes());
        let err = discover_crate_targets(&crate_dir).expect_err("missing pathless bin must error");
        assert!(err.contains("can't find `demo` bin"), "{err}");
        assert!(err.contains("src/bin/demo.rs"), "{err}");
        assert!(err.contains("src/bin/demo/main.rs"), "{err}");
    }

    #[test]
    fn pathless_nonpackage_named_bin_uses_bin_layout_precedence() {
        // name="tool" != package "demo": src/main.rs is never the default;
        // flat then nested, with the same ambiguity rule.
        let toml = b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nautobins = false\n\n\
                     [[bin]]\nname = \"tool\"\n";
        let flat_tmp = TempDir::new("p7-tool-flat");
        let flat_dir = flat_tmp.path().join("demo");
        write(&flat_dir, "Cargo.toml", toml);
        write(&flat_dir, "src/bin/tool.rs", b"fn main() {}\n");
        assert_eq!(paths(&flat_dir), vec!["src/bin/tool.rs".to_string()]);

        let nested_tmp = TempDir::new("p7-tool-nested");
        let nested_dir = nested_tmp.path().join("demo");
        write(&nested_dir, "Cargo.toml", toml);
        write(&nested_dir, "src/bin/tool/main.rs", b"fn main() {}\n");
        assert_eq!(paths(&nested_dir), vec!["src/bin/tool/main.rs".to_string()]);

        let amb_tmp = TempDir::new("p7-tool-amb");
        let amb_dir = amb_tmp.path().join("demo");
        write(&amb_dir, "Cargo.toml", toml);
        write(&amb_dir, "src/bin/tool.rs", b"fn main() {}\n");
        write(&amb_dir, "src/bin/tool/main.rs", b"fn main() {}\n");
        let err = discover_crate_targets(&amb_dir).expect_err("tool ambiguity errors");
        assert!(err.contains("cannot infer path for `tool` bin"), "{err}");
    }

    #[test]
    fn pathless_lib_table_defaults_to_src_lib_and_errors_when_missing() {
        // Cargo matrix L/M: an explicit [lib] without path defaults to
        // src/lib.rs; missing is a hard error even with autolib=false.
        let toml = b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nautolib = false\n\n[lib]\n";
        let ok_tmp = TempDir::new("p7-lib-ok");
        let ok_dir = ok_tmp.path().join("demo");
        write(&ok_dir, "Cargo.toml", toml);
        write(&ok_dir, "src/lib.rs", b"pub fn x() {}\n");
        let targets = discover_crate_targets(&ok_dir).expect("pathless [lib] resolves");
        assert!(
            targets
                .iter()
                .any(|t| t.kind == CrateTargetKind::Lib && t.path.ends_with("src/lib.rs")),
            "src/lib.rs must be the lib target: {targets:?}"
        );

        let missing_tmp = TempDir::new("p7-lib-missing");
        let missing_dir = missing_tmp.path().join("demo");
        write(&missing_dir, "Cargo.toml", toml);
        let err =
            discover_crate_targets(&missing_dir).expect_err("missing pathless [lib] must error");
        assert!(err.contains("can't find library `demo`"), "{err}");
        assert!(err.contains("src/lib.rs"), "{err}");
    }

    #[test]
    fn pathless_package_named_bin_matrix_with_and_without_lib() {
        // The exact CLI-required matrix at the resolver level: autobins=false
        // + pathless [[bin]] name="<pkg>" resolves src/main.rs both with and
        // without src/lib.rs, in directory and explicit-file modes.
        for with_lib in [true, false] {
            let tmp = TempDir::new(if with_lib {
                "p7-matrix-with-lib"
            } else {
                "p7-matrix-no-lib"
            });
            let crate_dir = tmp.path().join("demo");
            write(&crate_dir, "Cargo.toml", PATHLESS_PKG_BIN_TOML.as_bytes());
            write(&crate_dir, "src/main.rs", b"fn main() {}\n");
            if with_lib {
                write(&crate_dir, "src/lib.rs", b"pub fn x() {}\n");
            }

            let targets = discover_crate_targets(&crate_dir).expect("directory mode");
            assert!(
                targets
                    .iter()
                    .any(|t| { t.kind == CrateTargetKind::Bin && t.path.ends_with("src/main.rs") }),
                "with_lib={with_lib}: directory mode must include src/main.rs: {targets:?}"
            );
            if with_lib {
                assert!(
                    targets
                        .iter()
                        .any(|t| t.kind == CrateTargetKind::Lib && t.path.ends_with("src/lib.rs")),
                    "with_lib=true must also include src/lib.rs: {targets:?}"
                );
            } else {
                assert!(
                    !targets.iter().any(|t| t.kind == CrateTargetKind::Lib),
                    "with_lib=false must not invent a lib target: {targets:?}"
                );
            }

            assert!(
                explicit_file_is_crate_root(&crate_dir.join("src/main.rs")).expect("file mode"),
                "with_lib={with_lib}: explicit-file mode must classify src/main.rs as root"
            );
        }
    }

    #[test]
    fn r6_literal_edition_precedes_package_workspace_pointer() {
        // Codex R6 P1 #3, pinned against real Cargo 1.95 `cargo metadata`
        // (probe fixture /tmp/r6-p1-probe/e3): a member under a workspace
        // root carries `workspace = ".."` and a LITERAL `edition = "2015"`
        // while the workspace declares edition 2024. The literal must win;
        // with only the legacy top-level src/demo.rs present (no
        // src/main.rs), the 2015 legacy chain resolves src/demo.rs. The old
        // pointer-first ordering inherited 2024 and failed not-found.
        let tmp = TempDir::new("r6-p1-3-literal-beats-pointer");
        let ws_root = tmp.path().join("ws");
        write(
            &ws_root,
            "Cargo.toml",
            b"[workspace]\nmembers = [\"demo\"]\n\n[workspace.package]\nedition = \"2024\"\n",
        );
        let member = ws_root.join("demo");
        write(
            &member,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2015\"\nworkspace = \"..\"\nautobins = false\n\n[[bin]]\nname = \"demo\"\n",
        );
        write(&member, "src/demo.rs", b"fn main() {}\n");

        assert_eq!(paths(&member), vec!["src/demo.rs".to_string()]);
        assert!(
            explicit_file_is_crate_root(&member.join("src/demo.rs")).expect("file mode"),
            "src/demo.rs is the resolved root under the literal 2015 edition"
        );
    }

    #[test]
    fn r6_nearest_workspace_only_for_inherited_edition() {
        // Codex R6 P1 #4, pinned against real Cargo 1.95 (probe fixture
        // /tmp/r6-p1-probe/e4: `cargo metadata` rc=101 "`workspace.package.edition`
        // was not defined"): an OUTER workspace declares edition 2015, but
        // the NEAREST ancestor [workspace] (inner/) has no
        // [workspace.package].edition. `edition.workspace = true` must fail
        // closed against the nearest manifest only and must NOT walk to the
        // outer workspace and silently inherit 2015.
        let tmp = TempDir::new("r6-p1-4-nearest-only");
        let outer = tmp.path().join("outer");
        write(
            &outer,
            "Cargo.toml",
            b"[workspace]\nmembers = [\"inner\"]\n\n[workspace.package]\nedition = \"2015\"\n",
        );
        let inner = outer.join("inner");
        write(&inner, "Cargo.toml", b"[workspace]\nmembers = [\"demo\"]\n");
        let member = inner.join("demo");
        write(
            &member,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition.workspace = true\nautobins = false\n\n[[bin]]\nname = \"demo\"\n",
        );
        write(&member, "src/main.rs", b"fn main() {}\n");

        let err = discover_crate_targets(&member)
            .expect_err("nearest workspace lacking edition must be a hard error");
        assert!(
            err.contains("nearest workspace manifest")
                && err.contains("inner/Cargo.toml")
                && err.contains("[workspace.package].edition"),
            "error must name the nearest inner workspace and its missing edition: {err}"
        );
    }

    #[test]
    fn r6_pathless_bin_symlinked_nested_dir_is_not_a_candidate() {
        // Codex R6 P1 #2 exact case, pinned against real Cargo 1.95 metadata
        // (probe fixture /tmp/r6-p1-probe/case2): edition 2015,
        // autobins=false, path-less package-named [[bin]] demo; both
        // src/main.rs and the legacy top-level src/demo.rs exist;
        // src/bin/demo is a SYMLINK to an outside directory containing
        // main.rs. Cargo's non-following file_type().is_dir() classification
        // excludes the symlinked nested candidate, leaving exactly
        // src/main.rs as the one inferred match. The old code followed the
        // link, saw main + nested (+legacy), and the zero/>=2 branch ran the
        // 2015 legacy chain to wrongly return src/demo.rs.
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("r6-p1-2-symlink-nested");
        let crate_dir = tmp.path().join("demo");
        let outside = tmp.path().join("outside_target");
        write(
            &outside,
            "main.rs",
            b"fn main() { println!(\"outside\"); }\n",
        );
        write(
            &crate_dir,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2015\"\nautobins = false\n\n[[bin]]\nname = \"demo\"\n",
        );
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");
        write(&crate_dir, "src/demo.rs", b"fn main() {}\n");
        fs::create_dir_all(crate_dir.join("src/bin")).expect("create src/bin");
        symlink(&outside, crate_dir.join("src/bin/demo")).expect("symlink src/bin/demo");

        let targets = discover_crate_targets(&crate_dir).expect("resolves src/main.rs");
        let bins: Vec<&CrateTarget> = targets
            .iter()
            .filter(|target| target.kind == CrateTargetKind::Bin)
            .collect();
        assert_eq!(bins.len(), 1, "exactly one bin target: {targets:?}");
        assert!(
            bins[0].path.ends_with("src/main.rs"),
            "symlinked nested dir must not be followed; expected src/main.rs, got {}",
            bins[0].path.display()
        );
        assert!(
            explicit_file_is_crate_root(&crate_dir.join("src/main.rs")).expect("file mode"),
            "src/main.rs is the resolved root"
        );
        assert!(
            !explicit_file_is_crate_root(&crate_dir.join("src/demo.rs")).expect("file mode"),
            "src/demo.rs must NOT be selected via the legacy chain"
        );
        let linked_main = crate_dir.join("src/bin/demo/main.rs");
        assert!(
            !explicit_file_is_crate_root(&linked_main).expect("file mode"),
            "the symlink-reachable nested main.rs is not a crate root"
        );
    }

    #[test]
    fn r6_autobin_scan_skips_symlinked_dir_but_keeps_symlinked_flat_rs() {
        // Codex R6 P1 #2 second site: the implicit src/bin scan must mirror
        // Cargo's infer_any (targets.rs:744). A symlink at src/bin/<name>
        // to a directory is skipped (non-following is_dir), while a
        // symlinked flat src/bin/tool.rs to a real file IS discovered (the
        // .rs extension branch follows the link when the root is opened).
        // Pinned with real cargo metadata (probes V3/V6 under
        // /tmp/r6-p1-probe).
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("r6-p1-2-autobin-symlinks");
        let root = tmp.path();
        let crate_dir = root.join("demo");
        write(root, "outside_dir/main.rs", b"fn main() {}\n");
        write(root, "outside_tool.rs", b"fn main() {}\n");
        let outside_dir = root.join("outside_dir");
        let outside_file = root.join("outside_tool.rs");
        write(
            &crate_dir,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2015\"\n",
        );
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");
        fs::create_dir_all(crate_dir.join("src/bin")).expect("create src/bin");
        symlink(&outside_dir, crate_dir.join("src/bin/nestedlink")).expect("dir symlink");
        symlink(&outside_file, crate_dir.join("src/bin/tool.rs")).expect("file symlink");

        let mut found = paths(&crate_dir);
        found.sort();
        assert_eq!(
            found,
            vec!["src/bin/tool.rs".to_string(), "src/main.rs".to_string(),],
            "symlinked dir target skipped; symlinked flat .rs kept: {found:?}"
        );
    }

    // ---- Codex R7 P1 #1: Cargo 1.95 workspace.exclude/members precedence ----

    #[test]
    fn r7_workspace_pattern_glob_matcher_and_normalization() {
        // Normalization trims whitespace, leading ./ and trailing /.
        assert_eq!(normalize_workspace_pattern("./demo/"), "demo");
        assert_eq!(normalize_workspace_pattern("./crates/keep/"), "crates/keep");
        assert_eq!(normalize_workspace_pattern("  sub  "), "sub");

        // Plain entries match exactly and cover descendant directories, but
        // NOT a sibling with a component-wise prefix lookalike (`subx`).
        assert!(workspace_pattern_covers("demo", "demo"));
        assert!(workspace_pattern_covers("sub", "sub"));
        assert!(workspace_pattern_covers("sub", "sub/demo"));
        assert!(!workspace_pattern_covers("sub", "subx/demo"));
        assert!(!workspace_pattern_covers("sub", "other/demo"));

        // Single-component globs: `*` and `?` never cross `/`.
        assert!(workspace_pattern_covers("crates/*", "crates/keep"));
        assert!(!workspace_pattern_covers("crates/*", "crates/a/b"));
        assert!(workspace_pattern_covers("demo*", "demo"));
        assert!(workspace_pattern_covers("dem?", "demo"));
        assert!(!workspace_pattern_covers("dem?", "demo-x"));

        // Character classes (positive and negated, with ranges). The class
        // occupies exactly one character of `keep` (`k` + class + `ep`).
        assert!(workspace_pattern_covers("crates/k[e]ep", "crates/keep"));
        assert!(workspace_pattern_covers("crates/k[!x]ep", "crates/keep"));
        assert!(!workspace_pattern_covers("crates/k[!e]ep", "crates/keep"));
        assert!(workspace_pattern_covers("crates/[a-z]eep", "crates/keep"));
        assert!(!workspace_pattern_covers("crates/k[0-9]ep", "crates/keep"));

        // `**` crosses path separators; a leading `**/` matches deep paths.
        assert!(workspace_pattern_covers("crates/**", "crates/a/b"));
        assert!(workspace_pattern_covers("**/demo", "inner/demo"));

        // Normalized glob spellings with `./` and trailing `/` still match.
        assert!(workspace_pattern_covers("./crates/*/", "crates/keep"));
    }

    /// Build one R7 nested workspace-exclude matrix tree. Every member uses
    /// the edition-inheriting path-less package-named bin with the M+F+T
    /// layout (`src/main.rs`, `src/bin/demo.rs`, `src/demo.rs`): a modern
    /// inherited edition yields the M/F ambiguity error, while the 2015
    /// legacy chain resolves `src/demo.rs` exactly. Returns the member dir.
    fn r7_write_nested_case(
        tmp: &TempDir,
        outer_toml: &[u8],
        inner_rel: &str,
        inner_toml: Option<&[u8]>,
        member_rel: &str,
    ) -> PathBuf {
        let root = tmp.path();
        write(root, "Cargo.toml", outer_toml);
        if let Some(inner) = inner_toml {
            write(root, &format!("{inner_rel}/Cargo.toml"), inner);
        }
        let member = root.join(member_rel);
        write(
            &member,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition.workspace = true\n\
              autobins = false\n\n[[bin]]\nname = \"demo\"\n",
        );
        write(&member, "src/main.rs", b"fn main() {}\n");
        write(&member, "src/bin/demo.rs", b"fn main() {}\n");
        write(&member, "src/demo.rs", b"fn main() {}\n");
        member
    }

    const R7_OUTER_2024_DEMO: &[u8] =
        b"[workspace]\nmembers = [\"inner/demo\"]\n\n[workspace.package]\nedition = \"2024\"\n";
    const R7_OUTER_2015_DEMO: &[u8] =
        b"[workspace]\nmembers = [\"inner/demo\"]\n\n[workspace.package]\nedition = \"2015\"\n";
    const R7_OUTER_2024_SUB: &[u8] =
        b"[workspace]\nmembers = [\"inner/sub/demo\"]\n\n[workspace.package]\nedition = \"2024\"\n";
    const R7_OUTER_2024_CRATES: &[u8] =
        b"[workspace]\nmembers = [\"inner/crates/demo\"]\n\n[workspace.package]\nedition = \"2024\"\n";

    #[test]
    fn r7_workspace_exclude_members_precedence_matrix() {
        // (a) Outer ws includes `inner/demo` @2024; the inner ws excludes
        // plain `demo` and omits edition. The excluding inner ws is skipped
        // and the outer 2024 edition drives the modern M/F ambiguity.
        let a = TempDir::new("r7-a-exclude-plain");
        let a_member = r7_write_nested_case(
            &a,
            R7_OUTER_2024_DEMO,
            "inner",
            Some(b"[workspace]\nexclude = [\"demo\"]\n"),
            "inner/demo",
        );
        let err = discover_crate_targets(&a_member)
            .expect_err("(a) must inherit outer 2024 and hit the modern ambiguity");
        assert!(
            err.contains("`src/main.rs` and `src/bin/demo.rs`"),
            "(a) expected outer-2024 M/F ambiguity, got: {err}"
        );
        assert!(
            !err.contains("has no [workspace.package].edition"),
            "(a) must skip the edition-less excluding inner ws: {err}"
        );

        // (b) Inner ws lists `members = [\"demo\"]` AND
        // `exclude = [\"demo\"]` with no edition. `members` wins, so the
        // inner ws is selected and its missing edition is a hard error
        // (R6 P1 #4 intact); the outer 2015 must NOT be consulted.
        let b = TempDir::new("r7-b-members-beats-exclude");
        let b_member = r7_write_nested_case(
            &b,
            R7_OUTER_2015_DEMO,
            "inner",
            Some(b"[workspace]\nmembers = [\"demo\"]\nexclude = [\"demo\"]\n"),
            "inner/demo",
        );
        let err = discover_crate_targets(&b_member)
            .expect_err("(b) members precedence selects the edition-less inner ws");
        assert!(err.contains("nearest workspace manifest"), "(b) {err}");
        assert!(
            err.contains("inner/Cargo.toml"),
            "(b) names inner manifest: {err}"
        );
        assert!(err.contains("[workspace.package].edition"), "(b) {err}");

        // (c) Inner ws `exclude = [\"sub\"]` excludes the descendant package
        // at `inner/sub/demo` via directory-prefix; skip to outer @2024.
        let c = TempDir::new("r7-c-exclude-dir-prefix");
        let c_member = r7_write_nested_case(
            &c,
            R7_OUTER_2024_SUB,
            "inner",
            Some(b"[workspace]\nexclude = [\"sub\"]\n"),
            "inner/sub/demo",
        );
        let err = discover_crate_targets(&c_member)
            .expect_err("(c) descendant of an excluded dir must skip inner");
        assert!(
            err.contains("`src/main.rs` and `src/bin/demo.rs`"),
            "(c) expected outer-2024 M/F ambiguity, got: {err}"
        );

        // (d1) Glob `exclude = [\"crates/*\"]` with no matching members
        // entry covers `crates/demo`; the inner ws is skipped -> outer 2024.
        let d1 = TempDir::new("r7-d1-glob-exclude-skips");
        let d1_member = r7_write_nested_case(
            &d1,
            R7_OUTER_2024_CRATES,
            "inner",
            Some(b"[workspace]\nexclude = [\"crates/*\"]\n"),
            "inner/crates/demo",
        );
        let err = discover_crate_targets(&d1_member)
            .expect_err("(d1) glob exclude must skip the inner ws");
        assert!(
            err.contains("`src/main.rs` and `src/bin/demo.rs`"),
            "(d1) expected outer-2024 M/F ambiguity, got: {err}"
        );

        // (d2) `members = [\"crates/demo\"]` overrides
        // `exclude = [\"crates/*\"]`; the inner ws declares edition 2015, so
        // the legacy chain resolves the top-level `src/demo.rs` exactly
        // (proving the INNER workspace and its edition were selected).
        let d2 = TempDir::new("r7-d2-members-overrides-glob");
        let d2_member = r7_write_nested_case(
            &d2,
            R7_OUTER_2024_CRATES,
            "inner",
            Some(
                b"[workspace]\nmembers = [\"crates/demo\"]\nexclude = [\"crates/*\"]\n\n\
                  [workspace.package]\nedition = \"2015\"\n",
            ),
            "inner/crates/demo",
        );
        assert_eq!(
            paths(&d2_member),
            vec!["src/demo.rs".to_string()],
            "(d2) explicit members must beat the glob exclude and select inner 2015"
        );

        // (d3) Same members-over-glob precedence but the inner ws has no
        // edition: selecting inner is a hard missing-edition error rather
        // than falling through to the outer 2024.
        let d3 = TempDir::new("r7-d3-members-overrides-glob-no-ed");
        let d3_member = r7_write_nested_case(
            &d3,
            R7_OUTER_2024_CRATES,
            "inner",
            Some(b"[workspace]\nmembers = [\"crates/demo\"]\nexclude = [\"crates/*\"]\n"),
            "inner/crates/demo",
        );
        let err = discover_crate_targets(&d3_member)
            .expect_err("(d3) members precedence selects edition-less inner");
        assert!(
            err.contains("inner/Cargo.toml") && err.contains("[workspace.package].edition"),
            "(d3) must fail against the inner manifest only: {err}"
        );
    }

    // ---- Codex R7 P1 #2: explicit-file walk starts from the lexical path ----

    #[cfg(unix)]
    #[test]
    fn r7_explicit_symlink_outside_package_uses_lexical_manifest_walk() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("r7-symlink-outside");
        let root = tmp.path();
        let crate_dir = root.join("demo");
        write(
            &crate_dir,
            "Cargo.toml",
            b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        );
        // The real binary implementation lives OUTSIDE the package tree.
        write(
            root,
            "shared/tool_impl.rs",
            b"#![forbid(unsafe_code)]\n\nfn main() {}\n",
        );
        fs::create_dir_all(crate_dir.join("src/bin")).expect("create src/bin");
        let link = crate_dir.join("src/bin/tool.rs");
        // From `demo/src/bin/`, three `..` reach the temp root, then shared/.
        symlink("../../../shared/tool_impl.rs", &link).expect("create outside-target symlink");
        assert!(
            link.symlink_metadata()
                .expect("lstat link")
                .file_type()
                .is_symlink(),
            "fixture must be a symlink"
        );

        // The supplied symlink path is inside demo/: the lexical walk finds
        // demo/Cargo.toml and canonical identity matches the resolved flat bin.
        assert!(
            explicit_file_is_crate_root(&link).expect("lexical walk + canonical match"),
            "symlinked src/bin/tool.rs pointing outside the package must be a crate root"
        );

        // The out-of-tree target file named directly has no Cargo.toml above
        // it (root/shared is not a package) and is not a conventional root
        // name, so it is not classified as a root on its own.
        let outside_target = root.join("shared/tool_impl.rs");
        assert!(
            !explicit_file_is_crate_root(&outside_target).expect("outside target classification"),
            "the out-of-tree symlink target alone is not a crate root"
        );
    }
}
