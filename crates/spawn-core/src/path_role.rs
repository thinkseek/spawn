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
