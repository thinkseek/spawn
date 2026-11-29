//! The nodes' rules, each without a machine: names, the list's lines over
//! the P1 rows the store still holds, the retired verbs refused, and the
//! ratchet that keeps the retired P1 SSH track (ADR-008 Purge-2B) out.

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::{RETIRED_VERBS, USAGE, command, valid_name};
use serde_json::json;
use std::path::{Path, PathBuf};

#[test]
fn a_name_is_one_to_63_letters_digits_dots_dashes_or_underscores() {
    for name in ["runner", "desktop-gr", "x", "a.b_c-9", &"x".repeat(63)] {
        assert!(valid_name(name), "{name}");
    }
    for name in ["", "-x", ".x", "a b", "a/b", "a@b", &"x".repeat(64)] {
        assert!(!valid_name(name), "{name}");
    }
}

#[test]
fn the_list_says_how_each_node_is_reached_and_through_which_hops() {
    let nodes = json!([
        {"name": "legacy", "state": "live", "arch": "x86_64", "cores": 4, "heartbeat": null},
        {"name": "gw", "state": "live", "transport": "tcp", "mode": "direct", "via": [],
         "arch": "x86_64", "cores": 4, "heartbeat": null},
        {"name": "edge", "state": "lost", "transport": "udp", "mode": "hole_punch",
         "via": ["gw", "relay-hk"], "arch": "aarch64", "cores": 8, "heartbeat": null},
        {"name": "deep", "state": "live", "transport": "ssh", "via": ["jump"],
         "arch": "x86_64", "cores": 2, "heartbeat": null},
    ]);
    let lines = super::lines(&nodes, 0);
    assert!(lines[0].contains("TRANSPORT"), "{}", lines[0]);
    let line = |name: &str| {
        lines
            .iter()
            .find(|line| line.starts_with(name))
            .cloned()
            .unwrap_or_default()
    };
    assert!(line("legacy").contains(" ssh "), "{}", line("legacy"));
    assert!(line("gw").contains("tcp/direct"), "{}", line("gw"));
    assert!(!line("gw").contains("via"), "{}", line("gw"));
    assert!(line("edge").contains("udp/hole_punch"), "{}", line("edge"));
    assert!(
        line("edge").ends_with("via gw->relay-hk"),
        "{}",
        line("edge")
    );
    assert!(line("deep").contains("ssh/relay"), "{}", line("deep"));
}

#[test]
fn an_empty_list_points_to_v1_enrollment() {
    let lines = super::lines(&json!([]), 0);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("spawn node enroll-token"), "{}", lines[0]);
    assert!(!lines[0].contains("--ssh"), "{}", lines[0]);
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(ToString::to_string).collect()
}

/// Every retired verb (the P1 SSH track's `add` and `probe`, the sync
/// mesh's four) is refused with the way to v1, before any store is opened
/// (no database is set here) and before any of its flags is read.
#[test]
fn retired_verbs_are_refused_with_the_way_to_spawn_node_v1() {
    assert_eq!(
        RETIRED_VERBS,
        ["add", "probe", "serve", "register", "coord", "connect"]
    );
    for args in [
        "add edge --ssh ckl@edge --via jump",
        "add edge --tcp gw:7000",
        "probe edge --op inventory --json",
        "probe edge",
        "serve --tcp 127.0.0.1:7000",
        "register --to 127.0.0.1:7000 --name edge",
        "coord --ws 127.0.0.1:8443",
        "connect --coord wss://c.example/mesh --name edge",
    ] {
        let error = command(&words(args)).expect_err(args);
        assert!(
            error.contains("retired")
                && error.contains("spawn-node")
                && error.contains("spawn node enroll-token"),
            "{args}: {error}"
        );
        assert!(!error.contains("--ssh"), "{args}: {error}");
    }
}

#[test]
fn the_usage_names_only_the_live_verbs() {
    for live in [
        "spawn node list [--json]",
        "spawn node drain|undrain|remove <name>",
        "spawn node enroll-token <name>",
        "spawn node revoke <name>",
    ] {
        assert!(USAGE.contains(live), "{live}: {USAGE}");
    }
    for verb in RETIRED_VERBS {
        assert!(
            !USAGE.contains(&format!("spawn node {verb}")),
            "{verb}: {USAGE}"
        );
    }
    assert!(
        !USAGE.contains("--ssh") && !USAGE.contains("--via"),
        "{USAGE}"
    );
}

/// Every `.rs` file under `dir`, recursively.
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("a source directory") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// The ratchet (ADR-008 Purge-2B): no source of `spawn` brings back what
/// the retired P1 SSH track was built of: an `ssh` the primary runs at a
/// node, its hardening options and forwarded environment, the probe
/// scripts and their worker, the `--ssh`/`--via` join, its
/// `SPAWN_NODE_LOST_SECS` bound, the worker's `node.lost`/`node.back`/
/// `node.heartbeat` records or the `alert_plan` that raised and cleared
/// `node_lost` from them. The record and alert markers are matched with
/// every whitespace removed, so a reformatted `json!` still trips them;
/// reading those records (`records("node.lost")`, the store's history)
/// and the v1 nodes' liveness, which `spawn-postgres` records, stay. The
/// markers are spelled in pieces so this file does not match itself.
#[test]
fn the_retired_ssh_node_probe_track_stays_deleted() {
    let markers = [
        ["Command::new(", "\"ssh\")"].concat(),
        ["Strict", "HostKeyChecking"].concat(),
        ["ClearAll", "Forwardings"].concat(),
        ["ssh_", "forwarded_env"].concat(),
        ["SshForwarded", "Env"].concat(),
        ["ssh_", "command_via"].concat(),
        ["valid_", "ssh("].concat(),
        ["Heartbeat", "Scheduler"].concat(),
        ["nodes::", "Heartbeat"].concat(),
        ["probe_", "route("].concat(),
        ["node-", "probe"].concat(),
        ["--", "ssh <"].concat(),
        ["flags.get(\"", "ssh\")"].concat(),
        ["requires ", "--ssh"].concat(),
        ["\"SPAWN_NODE_", "LOST_SECS\""].concat(),
        ["node_", "lost_secs"].concat(),
    ];
    let squeezed_markers = [
        ["alert_", "plan("].concat(),
        ["\"kind\":\"node_", "lost\""].concat(),
        ["\"node_", "lost:{"].concat(),
        ["\"type\":\"node.", "lost\""].concat(),
        ["\"type\":\"node.", "back\""].concat(),
        ["\"type\":\"node.", "heartbeat\""].concat(),
        ["json!(\"node.", "lost\")"].concat(),
        ["json!(\"node.", "back\")"].concat(),
        ["json!(\"node.", "heartbeat\")"].concat(),
    ];
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 50, "the sources were read: {}", files.len());
    let this = src.join("nodes").join("tests.rs");
    let mut found = Vec::new();
    for file in files.iter().filter(|file| **file != this) {
        let text = std::fs::read_to_string(file).expect("a source file");
        for marker in &markers {
            if text.contains(marker.as_str()) {
                found.push(format!("{}: {marker}", file.display()));
            }
        }
        let squeezed: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        for marker in &squeezed_markers {
            if squeezed.contains(marker.as_str()) {
                found.push(format!("{}: {marker}", file.display()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "the retired SSH node probe is back:\n{}",
        found.join("\n")
    );
}
