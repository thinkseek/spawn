//! Language-specific resolution of extracted facts against the in-scope file inventory.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::feature_deps::{CodeGraph, FileEdge};

mod ecma_graph;
mod go_graph;
mod graph;
mod paths;
mod python_graph;
mod rust_graph;

/// Maximum re-export hops followed through Rust `pub use`, JS/TS barrels, or Python `__init__`.
pub const MAX_REEXPORT_DEPTH: u8 = 8;

pub(crate) fn build(inventory: &BTreeSet<String>, sources: &BTreeMap<String, String>) -> CodeGraph {
    let graphs = std::thread::scope(|scope| {
        let h_rust = scope.spawn(|| rust_graph::build_rust(inventory, sources));
        let h_ecma = scope.spawn(|| ecma_graph::build_ecma(inventory, sources));
        let h_py = scope.spawn(|| python_graph::build_python(inventory, sources));
        let go = go_graph::build_go(inventory, sources);
        [
            h_rust
                .join()
                .unwrap_or_else(|_| rust_graph::build_rust(inventory, sources)),
            h_ecma
                .join()
                .unwrap_or_else(|_| ecma_graph::build_ecma(inventory, sources)),
            h_py.join()
                .unwrap_or_else(|_| python_graph::build_python(inventory, sources)),
            go,
        ]
    });
    let (mut units, mut edges, mut files, mut diagnostics, mut external_imports) = (
        Vec::new(),
        BTreeSet::<FileEdge>::new(),
        BTreeMap::new(),
        Vec::new(),
        0,
    );
    for g in graphs {
        units.extend(g.units);
        edges.extend(g.edges);
        files.extend(g.files);
        diagnostics.extend(g.diagnostics);
        external_imports += g.external_imports;
    }
    graph::finish(units, edges, files, diagnostics, external_imports)
}
