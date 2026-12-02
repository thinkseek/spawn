//! Cargo target-root discovery for the `spawn-gate audit-rust` CLI
//! (Codex R2 High finding 9).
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
/// Rules implemented (matching Cargo's target auto-discovery):
///
/// - `src/lib.rs` is the implicit library unless `package.autolib = false`;
///   an explicit `[lib]` table contributes its `path` (default
///   `src/lib.rs` when the table exists without `path`).
/// - `src/main.rs` is the implicit package-named binary unless
///   `package.autobins = false`.
/// - Every `src/bin/*.rs` file is an implicit binary named after its stem.
/// - Every `src/bin/<dir>/main.rs` is an implicit binary named `<dir>`.
/// - Every `[[bin]]` entry contributes its explicit `path` (default
///   `src/bin/<name>.rs`, with a `src/bin/<name>/main.rs` fallback).
///
/// A present but unparseable `Cargo.toml`, an unreadable `src/bin`
/// directory, or a non-directory `root` is an error so callers fail closed
/// (CLI exit 2) instead of auditing a partial target set. A missing
/// `Cargo.toml` falls back to pure layout discovery (ad-hoc directories).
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
        add(
            &mut targets,
            root.join("src/lib.rs"),
            CrateTargetKind::Lib,
            lib_name.unwrap_or_else(|| {
                if package_name.is_empty() {
                    "lib".to_string()
                } else {
                    package_name.clone()
                }
            }),
        );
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
            // Cargo's default for a path-less explicit bin is src/bin/<name>.rs.
            let flat = root.join("src/bin").join(format!("{name}.rs"));
            if flat.is_file() {
                add(&mut targets, flat, CrateTargetKind::Bin, name);
            } else {
                let nested = root.join("src/bin").join(&name).join("main.rs");
                add(&mut targets, nested, CrateTargetKind::Bin, name);
            }
        }
    }

    Ok(targets.into_values().collect())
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
}
