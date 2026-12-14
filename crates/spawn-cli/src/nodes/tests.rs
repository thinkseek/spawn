//! Nodes CLI contract matrix: names, P1 list rendering, retired verbs, usage, and ADR-008 SSH ratchet.

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::{RETIRED_VERBS, USAGE, command, valid_name};
use serde_json::json;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).expect("dir") {
        let p = e.expect("e").path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn nodes_names_list_retired_verbs_and_ssh_ratchet_matrix() {
    for ok in ["runner", "desktop-gr", "x", "a.b_c-9", &"x".repeat(63)] {
        assert!(valid_name(ok));
    }
    for bad in ["", "-x", ".x", "a b", "a/b", "a@b", &"x".repeat(64)] {
        assert!(!valid_name(bad));
    }

    let nodes = json!([
        {"name":"legacy","state":"live","arch":"x86_64","cores":4,"heartbeat":null},
        {"name":"gw","state":"live","transport":"tcp","mode":"direct","via":[],"arch":"x86_64","cores":4,"heartbeat":null},
        {"name":"edge","state":"lost","transport":"udp","mode":"hole_punch","via":["gw","relay-hk"],"arch":"aarch64","cores":8,"heartbeat":null},
        {"name":"deep","state":"live","transport":"ssh","via":["jump"],"arch":"x86_64","cores":2,"heartbeat":null},
    ]);
    let ls = super::lines(&nodes, 0);
    let line = |n: &str| {
        ls.iter()
            .find(|l| l.starts_with(n))
            .cloned()
            .unwrap_or_default()
    };
    assert!(
        ls[0].contains("TRANSPORT")
            && line("legacy").contains(" ssh ")
            && line("gw").contains("tcp/direct")
            && !line("gw").contains("via")
            && line("edge").ends_with("via gw->relay-hk")
            && line("deep").contains("ssh/relay")
    );
    let empty = super::lines(&json!([]), 0);
    assert!(
        empty.len() == 1
            && empty[0].contains("spawn node enroll-token")
            && !empty[0].contains("--ssh")
    );

    assert_eq!(
        RETIRED_VERBS,
        ["add", "probe", "serve", "register", "coord", "connect"]
    );
    for args in [
        "add edge --ssh c@e --via j",
        "probe edge",
        "serve --tcp 127.0.0.1:7000",
        "register --to 127.0.0.1:7000 --name e",
        "coord --ws 127.0.0.1:8443",
        "connect --coord wss://c/m --name e",
    ] {
        let err = command(
            &args
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>(),
        )
        .expect_err(args);
        assert!(
            err.contains("retired")
                && err.contains("spawn-node")
                && err.contains("spawn node enroll-token")
                && !err.contains("--ssh")
        );
    }
    for live in [
        "spawn node list [--json]",
        "spawn node drain|undrain|remove <name>",
        "spawn node enroll-token <name>",
        "spawn node revoke <name>",
    ] {
        assert!(USAGE.contains(live));
    }
    for v in RETIRED_VERBS {
        assert!(!USAGE.contains(&format!("spawn node {v}")));
    }
    assert!(!USAGE.contains("--ssh") && !USAGE.contains("--via"));
}

#[test]
fn nodes_retired_ssh_probe_ratchet() {
    // ADR-008 Purge-2B ratchet: retired P1 SSH node probe markers stay deleted.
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
    let squeezed = [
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
    assert!(files.len() > 50);
    let this = src.join("nodes/tests.rs");
    let mut hits = Vec::new();
    for f in files.iter().filter(|f| **f != this) {
        let t = std::fs::read_to_string(f).unwrap();
        let sq: String = t.chars().filter(|c| !c.is_whitespace()).collect();
        for m in &markers {
            if t.contains(m.as_str()) {
                hits.push(format!("{}: {m}", f.display()));
            }
        }
        for m in &squeezed {
            if sq.contains(m.as_str()) {
                hits.push(format!("{}: {m}", f.display()));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "retired SSH probe markers:\n{}",
        hits.join("\n")
    );
}
