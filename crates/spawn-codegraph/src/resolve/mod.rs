//! Resolution. Rust: units and targets from `Cargo.toml`, module trees from
//! each target root, and every `use`, path and `include*!` resolved to a
//! file of the in-scope inventory. JavaScript / TypeScript: npm units from
//! `package.json`, `tsconfig.json` / `jsconfig.json` paths, and every
//! import, re-export, `import(...)` and `require(...)` resolved the same
//! way, named imports followed through barrels.
//!
//! A pure function of its inputs: it looks paths up in the inventory set it
//! is given and never probes a disk, so it cannot read an excluded or
//! secret file and is testable from string tables.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::feature_deps::{CodeGraph, FileEdge};

mod ecma_graph;
mod go_graph;
mod graph;
mod paths;
mod python_graph;
mod rust_graph;

#[cfg(test)]
mod tests;

use self::ecma_graph::build_ecma;
use self::go_graph::build_go;
use self::python_graph::build_python;
use self::rust_graph::build_rust;

/// Maximum number of re-export hops followed through Rust `pub use`,
/// JS/TS barrel files, or Python `__init__.py` packages before stopping.
pub const MAX_REEXPORT_DEPTH: u8 = 8;

/// Build the code graph of every source and manifest in `sources` (path
/// to text): Rust and `Cargo.toml`, JavaScript / TypeScript and
/// `package.json` / `tsconfig.json`, Python and `pyproject.toml`, and Go
/// and `go.mod`. References resolve only to paths in `inventory`, the
/// in-scope file set.
pub(crate) fn build(inventory: &BTreeSet<String>, sources: &BTreeMap<String, String>) -> CodeGraph {
    let rust_ecma = merge(
        build_rust(inventory, sources),
        build_ecma(inventory, sources),
    );
    let with_py = merge(rust_ecma, build_python(inventory, sources));
    merge(with_py, build_go(inventory, sources))
}

/// Merge two language graphs into one.
fn merge(mut first: CodeGraph, second: CodeGraph) -> CodeGraph {
    first.units.extend(second.units);
    first
        .units
        .sort_by(|a, b| (&a.id, &a.root).cmp(&(&b.id, &b.root)));
    let edges: BTreeSet<FileEdge> = first.edges.into_iter().chain(second.edges).collect();
    first.edges = edges.into_iter().collect();
    first.files.extend(second.files);
    first.diagnostics.extend(second.diagnostics);
    first.diagnostics.sort();
    first.diagnostics.dedup();
    first.external_imports += second.external_imports;
    first
}
