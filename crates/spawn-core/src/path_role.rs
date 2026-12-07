//! Canonical path-role classification for Spawn repositories.
//!
//! Pure, IO-free single source of truth shared by:
//! - [`crate::feature_deps`] when filtering test, bench, and example paths out
//!   of the production dependency graph;
//! - [`crate::coord::chain`] when deciding whether a changed path is a
//!   documentation file, a binary asset, or an external test/scenario suite
//!   exempt from `ADR-013` static scanning.

use std::ffi::OsStr;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Semantic role of a repository-relative file path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PathRole {
    /// Production code or configuration subject to dependency and `ADR-013` checks.
    ProductionSource {},
    /// Rust test files or test modules inside a crate's `src/` tree (or named
    /// `tests.rs` / `*_test.rs` / `*_tests.rs`). Excluded from the production
    /// dependency graph, yet still scanned by `ADR-013` (`#[cfg(test)]` is
    /// enforced inside Rust files).
    InCrateRustTest {},
    /// External test suites, fixtures, benchmarks, and example programs outside
    /// crate `src/` trees (`tests/`, `test/`, `__tests__/`, `benches/`,
    /// `examples/`, `testdata/`, `*.test.*`, `*.spec.*`, `test-*.sh`,
    /// `test_*.py`, `*_test.py`, `*_test.go`).
    ExternalTestSuite {},
    /// RSI scenario directory or scripts under `rsi/scenarios`.
    RsiScenario {},
    /// Non-executable prose documentation (`.md`, `.markdown`, `.txt`, `.rst`, `.adoc`).
    Documentation {},
    /// Known non-UTF-8 binary assets (images, fonts, PDFs).
    BinaryAsset {},
}

impl PathRole {
    /// Whether this path is excluded from the production feature dependency graph.
    pub const fn is_excluded_from_prod_dep_graph(self) -> bool {
        matches!(self, Self::InCrateRustTest {} | Self::ExternalTestSuite {})
    }

    /// Whether this path is exempt from `ADR-013` `SPAWN_*_TEST*` scanning.
    ///
    /// [`PathRole::InCrateRustTest`] intentionally returns `false` so Rust test
    /// files under `src/` must still guard test-only tokens with
    /// `#[cfg(test)]` or `#![cfg(test)]`.
    pub const fn is_exempt_from_adr013_scan(self) -> bool {
        matches!(self, Self::ExternalTestSuite {} | Self::RsiScenario {})
    }

    /// Whether this path is non-executable documentation exempt from production
    /// source snapshots and `ADR-013` scanning.
    pub const fn is_documentation(self) -> bool {
        matches!(self, Self::Documentation {})
    }

    /// Whether this path is a known non-UTF-8 binary asset exempt from UTF-8
    /// production source snapshots.
    pub const fn is_binary_asset(self) -> bool {
        matches!(self, Self::BinaryAsset {})
    }
}

fn is_doc_ext(ext: Option<&str>) -> bool {
    matches!(ext, Some("md" | "markdown" | "txt" | "rst" | "adoc"))
}

fn is_binary_ext(ext: Option<&str>) -> bool {
    matches!(
        ext,
        Some(
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "ico"
                | "bmp"
                | "woff"
                | "woff2"
                | "ttf"
                | "otf"
                | "eot"
                | "pdf"
        )
    )
}

fn is_js_ts_test_filename(name: &str) -> bool {
    [
        ".test.ts",
        ".test.tsx",
        ".spec.ts",
        ".spec.tsx",
        ".test.js",
        ".test.jsx",
        ".spec.js",
        ".spec.jsx",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix))
}

/// Classify a repository-relative path into its canonical [`PathRole`].
///
/// Leading `./` segments are stripped before matching. Documentation and binary
/// asset extensions take precedence so prose/assets under test directories
/// remain exempt from UTF-8 production source snapshots.
pub fn classify_path(path: &str) -> PathRole {
    let mut trimmed = path;
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let ext = Path::new(name)
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase);
    let ext_ref = ext.as_deref();

    if is_doc_ext(ext_ref) {
        return PathRole::Documentation {};
    }
    if is_binary_ext(ext_ref) {
        return PathRole::BinaryAsset {};
    }
    if trimmed == "rsi/scenarios" || trimmed.starts_with("rsi/scenarios/") {
        return PathRole::RsiScenario {};
    }

    let has_test_dir_segment = trimmed.split('/').any(|seg| {
        matches!(
            seg,
            "tests" | "test" | "__tests__" | "benches" | "examples" | "testdata"
        )
    });

    if ext_ref == Some("rs") {
        let has_src_segment = trimmed.split('/').any(|seg| seg == "src");
        let is_rust_test_filename =
            name == "tests.rs" || name.ends_with("_test.rs") || name.ends_with("_tests.rs");
        return if has_src_segment {
            if has_test_dir_segment || is_rust_test_filename {
                PathRole::InCrateRustTest {}
            } else {
                PathRole::ProductionSource {}
            }
        } else if has_test_dir_segment {
            PathRole::ExternalTestSuite {}
        } else if is_rust_test_filename {
            PathRole::InCrateRustTest {}
        } else {
            PathRole::ProductionSource {}
        };
    }

    let is_external_test_file = has_test_dir_segment
        || name.ends_with("_test.py")
        || (name.starts_with("test_") && matches!(ext_ref, Some("py" | "pyi")))
        || name.ends_with("_test.go")
        || (name.starts_with("test-") && ext_ref == Some("sh"))
        || is_js_ts_test_filename(name);

    if is_external_test_file {
        PathRole::ExternalTestSuite {}
    } else {
        PathRole::ProductionSource {}
    }
}

#[cfg(test)]
mod tests {
    use super::{PathRole, classify_path};

    #[test]
    fn path_role_serde_roundtrip_and_deny_unknown_fields() {
        for role in [
            PathRole::ProductionSource {},
            PathRole::InCrateRustTest {},
            PathRole::ExternalTestSuite {},
            PathRole::RsiScenario {},
            PathRole::Documentation {},
            PathRole::BinaryAsset {},
        ] {
            let encoded = serde_json::to_string(&role).expect("serialize PathRole");
            let decoded: PathRole = serde_json::from_str(&encoded).expect("deserialize PathRole");
            assert_eq!(decoded, role);
        }

        for bogus in [
            r#"{"kind":"production_source","extra":1}"#,
            r#"{"kind":"in_crate_rust_test","extra":true}"#,
            r#"{"kind":"external_test_suite","extra":"x"}"#,
            r#"{"kind":"rsi_scenario","extra":[]}"#,
            r#"{"kind":"documentation","extra":null}"#,
            r#"{"kind":"binary_asset","extra":0}"#,
            r#"{"kind":"unknown_role"}"#,
        ] {
            assert!(
                serde_json::from_str::<PathRole>(bogus).is_err(),
                "must reject {bogus}"
            );
        }
    }

    #[test]
    fn in_crate_rust_tests_exclude_prod_graph_but_keep_adr013_scan() {
        for path in [
            "crates/spawn-core/src/tests/rogue.rs",
            "crates/spawn-cli/src/coord_cli/tests.rs",
            "crates/spawn-cli/src/coord_cli/fake_tests.rs",
            "crates/spawn-core/src/foo_test.rs",
            "crates/spawn-core/src/test/helper.rs",
            "./crates/spawn-core/src/tests/a.rs",
            "a_test.rs",
            "tests.rs",
        ] {
            let role = classify_path(path);
            assert_eq!(role, PathRole::InCrateRustTest {}, "{path}");
            assert!(role.is_excluded_from_prod_dep_graph(), "{path}");
            assert!(!role.is_exempt_from_adr013_scan(), "{path}");
            assert!(!role.is_documentation(), "{path}");
            assert!(!role.is_binary_asset(), "{path}");
        }
    }

    #[test]
    fn external_test_suites_exclude_prod_graph_and_exempt_adr013() {
        for path in [
            "crates/spawn-core/tests/api.rs",
            "crates/spawn-core/testdata/spawn-ipc-v1/events.ndjson",
            "crates/spawn-core/testdata/nested/helper.rs",
            "scripts/test-deploy.sh",
            "./scripts/test-deploy.SH",
            "web/src/App.test.tsx",
            "web/src/App.spec.ts",
            "web/src/App.test.jsx",
            "web/src/App.spec.js",
            "web/test/featureTruth.test.ts",
            "web/src/__tests__/foo.ts",
            "scripts/test_foo.py",
            "scripts/test_foo.pyi",
            "scripts/foo_test.py",
            "pkg/bar_test.go",
            "crates/spawn-host/examples/storage_benchmark.rs",
            "crates/foo/benches/perf.rs",
        ] {
            let role = classify_path(path);
            assert_eq!(role, PathRole::ExternalTestSuite {}, "{path}");
            assert!(role.is_excluded_from_prod_dep_graph(), "{path}");
            assert!(role.is_exempt_from_adr013_scan(), "{path}");
            assert!(!role.is_documentation(), "{path}");
            assert!(!role.is_binary_asset(), "{path}");
        }
    }

    #[test]
    fn rsi_scenarios_exempt_adr013_without_prod_dep_exclusion() {
        for path in [
            "rsi/scenarios",
            "rsi/scenarios/040.sh",
            "rsi/scenarios/nightly/029.sh",
            "././rsi/scenarios/040.sh",
        ] {
            let role = classify_path(path);
            assert_eq!(role, PathRole::RsiScenario {}, "{path}");
            assert!(role.is_exempt_from_adr013_scan(), "{path}");
            assert!(!role.is_excluded_from_prod_dep_graph(), "{path}");
            assert!(!role.is_documentation(), "{path}");
            assert!(!role.is_binary_asset(), "{path}");
        }
    }

    #[test]
    fn documentation_and_binary_assets_classify_precisely() {
        for path in [
            "docs/guide.md",
            "docs/spec.markdown",
            "notes.txt",
            "README.rst",
            "manual.adoc",
            "DOCS/GUIDE.MD",
            "crates/foo/tests/README.md",
            "rsi/scenarios/notes.md",
            "crates/spawn-postgres/tests/verification-133-brief.txt",
        ] {
            let role = classify_path(path);
            assert_eq!(role, PathRole::Documentation {}, "{path}");
            assert!(role.is_documentation(), "{path}");
            assert!(!role.is_binary_asset(), "{path}");
            assert!(!role.is_excluded_from_prod_dep_graph(), "{path}");
            assert!(!role.is_exempt_from_adr013_scan(), "{path}");
        }

        for path in [
            "web/public/logo.png",
            "a.jpg",
            "a.jpeg",
            "a.gif",
            "a.webp",
            "a.ico",
            "a.bmp",
            "a.woff",
            "a.woff2",
            "a.ttf",
            "a.otf",
            "a.eot",
            "a.pdf",
            "assets/LOGO.PNG",
            "testdata/icon.png",
        ] {
            let role = classify_path(path);
            assert_eq!(role, PathRole::BinaryAsset {}, "{path}");
            assert!(role.is_binary_asset(), "{path}");
            assert!(!role.is_documentation(), "{path}");
            assert!(!role.is_excluded_from_prod_dep_graph(), "{path}");
            assert!(!role.is_exempt_from_adr013_scan(), "{path}");
        }
    }

    #[test]
    fn production_source_handles_dot_prefix_and_dotfiles() {
        for path in [
            "crates/spawn-core/src/lib.rs",
            "./crates/spawn-core/src/lib.rs",
            "docs/helper.sh",
            "crates/foo/build.rs",
            "scripts/deploy.sh",
            ".md",
            "dir/.md",
            "a.md.bak",
            "test-helper.py",
            "crates/spawn-core/src/testing.rs",
        ] {
            let role = classify_path(path);
            assert_eq!(role, PathRole::ProductionSource {}, "{path}");
            assert!(!role.is_excluded_from_prod_dep_graph(), "{path}");
            assert!(!role.is_exempt_from_adr013_scan(), "{path}");
            assert!(!role.is_documentation(), "{path}");
            assert!(!role.is_binary_asset(), "{path}");
        }
    }
}
