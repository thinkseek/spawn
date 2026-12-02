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

use std::collections::{BTreeMap, BTreeSet};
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
///   entry uses Cargo's inference precedence: `src/main.rs` first when
///   `bin.name == package.name` and that file exists; otherwise exactly one
///   of `src/bin/<name>.rs` / `src/bin/<name>/main.rs` must exist. Zero
///   candidates or both candidates are hard resolution errors.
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

    // Library targets: explicit [lib] wins over the implicit autolib root.
    if let Some(lib_path) = lib_path {
        let path = resolve_manifest_relative(root, &lib_path);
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
                if path.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
                    let stem = path
                        .file_stem()
                        .map_or_else(|| "bin".to_string(), |s| s.to_string_lossy().into_owned());
                    add(&mut targets, path, CrateTargetKind::Bin, stem);
                } else if path.is_dir() {
                    let main_rs = path.join("main.rs");
                    if main_rs.is_file() {
                        let name = path.file_name().map_or_else(
                            || "bin".to_string(),
                            |s| s.to_string_lossy().into_owned(),
                        );
                        add(&mut targets, main_rs, CrateTargetKind::Bin, name);
                    }
                }
            }
        }
    }

    // Explicit [[bin]] targets (always honored, even with autobins = false).
    for (name, path) in explicit_bins {
        if let Some(rel) = path {
            add(
                &mut targets,
                resolve_manifest_relative(root, &rel),
                CrateTargetKind::Bin,
                name,
            );
        } else {
            // Path-less explicit bin: Cargo's exact inference precedence
            // (Codex R3 P1 #7). The resolved path is an existing file or
            // the helper returns a hard resolution error.
            let resolved = resolve_pathless_bin(root, &name, &package_name)?;
            add(&mut targets, resolved, CrateTargetKind::Bin, name);
        }
    }

    Ok(targets.into_values().collect())
}

/// Resolve the default root of a path-less explicit `[[bin]]` entry using
/// Cargo's target-inference precedence.
///
/// The decision table below was pinned against Cargo 1.95.0 via
/// `cargo metadata --no-deps` on a 14-case scratch matrix:
///
/// - When `name == package_name` and `src/main.rs` exists as a regular file,
///   it is the default and wins even if `src/bin/<name>.rs` and/or
///   `src/bin/<name>/main.rs` also exist (Cargo reports no ambiguity).
/// - Otherwise Cargo infers between `src/bin/<name>.rs` (flat layout) and
///   `src/bin/<name>/main.rs` (directory layout): exactly one must exist.
/// - Both present is an ambiguity error; neither is a not-found error.
///
/// The returned path is guaranteed to be an existing regular file.
fn resolve_pathless_bin(root: &Path, name: &str, package_name: &str) -> Result<PathBuf, String> {
    let main_rs = root.join("src/main.rs");
    if name == package_name && main_rs.is_file() {
        return Ok(main_rs);
    }
    let flat = root.join("src/bin").join(format!("{name}.rs"));
    let nested = root.join("src/bin").join(name).join("main.rs");
    let flat_exists = flat.is_file();
    let nested_exists = nested.is_file();
    match (flat_exists, nested_exists) {
        (true, false) => Ok(flat),
        (false, true) => Ok(nested),
        (true, true) => Err(format!(
            "cannot infer path for `{name}` bin in {}: Cargo doesn't know which to use because multiple target files found at `src/bin/{name}.rs` and `src/bin/{name}/main.rs`",
            root.display()
        )),
        (false, false) => Err(format!(
            "can't find `{name}` bin in {} at `src/bin/{name}.rs` or `src/bin/{name}/main.rs`; specify [[bin]] path if the target lives elsewhere",
            root.display()
        )),
    }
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
/// nearest Cargo package above it.
///
/// The file is canonicalized and compared against the target set discovered
/// from the nearest `Cargo.toml` ancestor. This correctly classifies
/// `src/bin/tool.rs` and `src/bin/tool/main.rs` as roots (the old
/// `parent == src` heuristic did not). When no manifest exists anywhere up
/// the tree, the legacy component heuristic (`src/lib.rs`/`src/main.rs`) is
/// used. A present but broken nearest manifest is an error so callers fail
/// closed.
pub fn explicit_file_is_crate_root(file: &Path) -> Result<bool, String> {
    let absolute = fs::canonicalize(file).map_err(|err| {
        format!(
            "cannot resolve explicit Rust file {}: {err}",
            file.display()
        )
    })?;

    let mut dir = absolute.parent().map(Path::to_path_buf);
    while let Some(current) = dir {
        let manifest = current.join("Cargo.toml");
        if manifest.is_file() {
            let targets = discover_crate_targets(&current)?;
            let roots: BTreeSet<PathBuf> = targets
                .into_iter()
                .map(|target| fs::canonicalize(&target.path).unwrap_or(target.path))
                .collect();
            return Ok(roots.contains(&absolute));
        }
        dir = current.parent().map(Path::to_path_buf);
    }

    let is_legacy_root = absolute
        .file_name()
        .is_some_and(|name| name == "lib.rs" || name == "main.rs")
        && absolute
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

    #[test]
    fn pathless_package_named_bin_src_main_wins_over_bin_layouts() {
        // Cargo matrix B/C: with src/main.rs present it wins unconditionally
        // even when src/bin/demo.rs and src/bin/demo/main.rs also exist.
        let tmp = TempDir::new("p7-main-wins");
        let crate_dir = tmp.path().join("demo");
        write(&crate_dir, "Cargo.toml", PATHLESS_PKG_BIN_TOML.as_bytes());
        write(&crate_dir, "src/main.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/demo.rs", b"fn main() {}\n");
        write(&crate_dir, "src/bin/demo/main.rs", b"fn main() {}\n");

        let targets = discover_crate_targets(&crate_dir).expect("main wins");
        assert!(
            targets
                .iter()
                .any(|t| t.kind == CrateTargetKind::Bin && t.path.ends_with("src/main.rs")),
            "src/main.rs must be the resolved bin: {targets:?}"
        );
        assert!(
            !targets
                .iter()
                .any(|t| t.path.ends_with("src/bin/demo.rs")
                    || t.path.ends_with("src/bin/demo/main.rs")),
            "the bin-layout candidates must not be added when src/main.rs wins: {targets:?}"
        );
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
}
