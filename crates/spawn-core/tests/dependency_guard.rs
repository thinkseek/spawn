//! Workspace dependency-closure guardrails.
//!
//! Ensures core, CAS, host, storage, KDF and codegraph crates never pull
//! TLS, key-management, base64 or HTTP server dependencies (`ring`, `rustls`,
//! `rustls-pki-types`, `webpki-roots`, `zeroize`, `base64`, `tiny_http`, or
//! `spawn-node-proto`), retains `sha1` in `Cargo.lock`, and keeps
//! `spawn-cli/src/integrate/` free of `spawn_node_proto` imports.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const NO_CRYPTO_NO_BASE64_CRATES: [&str; 6] = [
    "spawn-core",
    "spawn-cas",
    "spawn-host",
    "spawn-kdf",
    "spawn-codegraph",
    "spawn-jev",
];

const BANNED_ALL: [&str; 8] = [
    "ring",
    "rustls",
    "rustls-pki-types",
    "webpki-roots",
    "zeroize",
    "base64",
    "tiny_http",
    "spawn-node-proto",
];

const BANNED_POSTGRES_TRANSITIVE: [&str; 7] = [
    "ring",
    "rustls",
    "rustls-pki-types",
    "webpki-roots",
    "zeroize",
    "tiny_http",
    "spawn-node-proto",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn parse_cargo_lock(lock: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut graph: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut current_name: Option<String> = None;
    let mut in_deps = false;

    for line in lock.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            if let Some(name) = current_name.take() {
                graph.entry(name).or_default();
            }
            in_deps = false;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("name = \"")
            && let Some(name) = rest.strip_suffix('"')
        {
            current_name = Some(name.to_string());
            graph.entry(name.to_string()).or_default();
            continue;
        }
        if trimmed == "dependencies = [" {
            in_deps = true;
            continue;
        }
        if in_deps {
            if trimmed == "]" {
                in_deps = false;
                continue;
            }
            if let Some(name) = current_name.as_ref()
                && let Some(quoted) = trimmed.strip_suffix(',').or(Some(trimmed))
                && let Some(inner) = quoted.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                && let Some(dep_name) = inner.split_whitespace().next()
            {
                graph
                    .entry(name.clone())
                    .or_default()
                    .insert(dep_name.to_string());
            }
        }
    }
    if let Some(name) = current_name {
        graph.entry(name).or_default();
    }
    graph
}

fn transitive_deps(graph: &BTreeMap<String, BTreeSet<String>>, root: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(root.to_string());
    while let Some(pkg) = queue.pop_front() {
        if let Some(deps) = graph.get(&pkg) {
            for dep in deps {
                if seen.insert(dep.clone()) {
                    queue.push_back(dep.clone());
                }
            }
        }
    }
    seen
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read directory") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if entry.file_type().expect("file type").is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn direct_dependencies_section(toml: &str) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    let mut in_deps = false;
    for line in toml.lines() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') {
            in_deps = trimmed == "[dependencies]";
            continue;
        }
        if in_deps && let Some((key, _)) = trimmed.split_once('=') {
            deps.insert(key.trim().to_string());
        }
    }
    deps
}

#[test]
fn restricted_crates_pull_no_tls_crypto_base64_or_node_proto() {
    let root = repo_root();
    let lock = fs::read_to_string(root.join("Cargo.lock")).expect("read Cargo.lock");
    let graph = parse_cargo_lock(&lock);
    assert!(
        graph.contains_key("sha1"),
        "sha1 must remain present in Cargo.lock"
    );

    for krate in NO_CRYPTO_NO_BASE64_CRATES {
        assert!(
            graph.contains_key(krate),
            "{krate} missing from workspace Cargo.lock"
        );
        let manifest =
            fs::read_to_string(root.join("crates").join(krate).join("Cargo.toml")).expect("toml");
        let direct = direct_dependencies_section(&manifest);
        assert!(
            !direct.contains("spawn-postgres") && !direct.contains("postgres"),
            "{krate} must not depend directly on postgres/spawn-postgres"
        );
        for banned in BANNED_ALL {
            assert!(
                !direct.contains(banned),
                "{krate} Cargo.toml directly depends on banned crate {banned}"
            );
        }

        let deps = transitive_deps(&graph, krate);
        for banned in BANNED_POSTGRES_TRANSITIVE {
            assert!(
                !deps.contains(banned),
                "restricted crate {krate} transitively depends on banned crate {banned}"
            );
        }
        if deps.contains("base64") {
            assert!(
                deps.contains("postgres-protocol"),
                "restricted crate {krate} pulls base64 outside postgres-protocol dev-dependencies"
            );
        }
    }

    assert!(
        graph.contains_key("spawn-postgres"),
        "spawn-postgres missing from workspace Cargo.lock"
    );
    let pg_deps = transitive_deps(&graph, "spawn-postgres");
    for banned in BANNED_POSTGRES_TRANSITIVE {
        assert!(
            !pg_deps.contains(banned),
            "spawn-postgres transitively depends on banned crate {banned}"
        );
    }
    assert!(
        !graph["spawn-postgres"].contains("base64"),
        "spawn-postgres must not directly depend on base64"
    );

    // Ensure no restricted crate's transitive closure introduces base64 except postgres-protocol.
    let base64_users: Vec<&str> = graph
        .iter()
        .filter(|(_, deps)| deps.contains("base64"))
        .map(|(name, _)| name.as_str())
        .collect();
    for user in &base64_users {
        for krate in NO_CRYPTO_NO_BASE64_CRATES {
            let mut without_pg = graph.clone();
            without_pg.remove("postgres-protocol");
            let clean_deps = transitive_deps(&without_pg, krate);
            assert!(
                !clean_deps.contains("base64"),
                "restricted crate {krate} pulls base64 outside postgres-protocol (via {user})"
            );
        }
    }
}

#[test]
fn integrate_module_has_zero_spawn_node_proto_references() {
    let integrate_dir = repo_root().join("crates/spawn-cli/src/integrate");
    let mut files = Vec::new();
    collect_rs_files(&integrate_dir, &mut files);
    assert!(!files.is_empty(), "expected integrate/*.rs files");
    for path in files {
        let text = fs::read_to_string(&path).expect("read rs file");
        assert!(
            !text.contains("spawn_node_proto"),
            "{} must not depend on spawn_node_proto",
            path.display()
        );
    }
}

fn is_test_only_src_file(src_root: &Path, path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name == "tests.rs" || name.ends_with("_tests.rs") {
        return true;
    }
    path.strip_prefix(src_root)
        .ok()
        .is_some_and(|rel| rel.components().any(|c| c.as_os_str() == "tests"))
}

fn rel_path_unix(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .expect("path inside repo root")
        .to_string_lossy()
        .replace('\\', "/")
}

fn is_ident_boundary_before(bytes: &[u8], i: usize) -> bool {
    i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')
}

fn skip_comment(bytes: &[u8], i: usize) -> Option<usize> {
    let n = bytes.len();
    if i + 1 >= n || bytes[i] != b'/' {
        return None;
    }
    if bytes[i + 1] == b'/' {
        let mut j = i + 2;
        while j < n && bytes[j] != b'\n' {
            j += 1;
        }
        return Some(j);
    }
    if bytes[i + 1] == b'*' {
        let mut j = i + 2;
        let mut depth = 1usize;
        while j + 1 < n && depth > 0 {
            if bytes[j] == b'/' && bytes[j + 1] == b'*' {
                depth += 1;
                j += 2;
            } else if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                depth -= 1;
                j += 2;
            } else {
                j += 1;
            }
        }
        return Some(j.min(n));
    }
    None
}

fn skip_raw_string_literal(bytes: &[u8], i: usize) -> Option<usize> {
    let n = bytes.len();
    if !matches!(bytes[i], b'r' | b'b' | b'c') || !is_ident_boundary_before(bytes, i) {
        return None;
    }
    let mut p = if matches!(bytes[i], b'b' | b'c') {
        i + 1
    } else {
        i
    };
    if bytes.get(p) != Some(&b'r') {
        return None;
    }
    p += 1;
    let hashes_start = p;
    while p < n && bytes[p] == b'#' {
        p += 1;
    }
    if bytes.get(p) != Some(&b'"') {
        return None;
    }
    let hashes = p - hashes_start;
    let mut j = p + 1;
    while j < n {
        if bytes[j] == b'"'
            && j + 1 + hashes <= n
            && bytes[j + 1..j + 1 + hashes].iter().all(|&b| b == b'#')
        {
            return Some(j + 1 + hashes);
        }
        j += 1;
    }
    Some(n)
}

fn skip_quoted_string(bytes: &[u8], i: usize) -> Option<usize> {
    let n = bytes.len();
    let mut j = if bytes[i] == b'"' {
        i + 1
    } else if matches!(bytes[i], b'b' | b'c')
        && bytes.get(i + 1) == Some(&b'"')
        && is_ident_boundary_before(bytes, i)
    {
        i + 2
    } else {
        return None;
    };
    while j < n {
        if bytes[j] == b'\\' {
            j = (j + 2).min(n);
        } else if bytes[j] == b'"' {
            return Some(j + 1);
        } else {
            j += 1;
        }
    }
    Some(n)
}

fn skip_char_literal(bytes: &[u8], i: usize) -> Option<usize> {
    let n = bytes.len();
    let c = if bytes[i] == b'\'' {
        i + 1
    } else if bytes[i] == b'b'
        && bytes.get(i + 1) == Some(&b'\'')
        && is_ident_boundary_before(bytes, i)
    {
        i + 2
    } else {
        return None;
    };
    if c < n && bytes[c] == b'\\' {
        let mut j = c + 2;
        while j < n && bytes[j] != b'\'' && bytes[j] != b'\n' {
            j += 1;
        }
        if bytes.get(j) == Some(&b'\'') {
            return Some(j + 1);
        }
    } else if c + 1 < n && bytes[c + 1] == b'\'' && bytes[c] != b'\'' && bytes[c] != b'\n' {
        return Some(c + 2);
    }
    None
}

fn skip_comment_or_literal(bytes: &[u8], i: usize) -> Option<usize> {
    skip_comment(bytes, i)
        .or_else(|| skip_raw_string_literal(bytes, i))
        .or_else(|| skip_quoted_string(bytes, i))
        .or_else(|| skip_char_literal(bytes, i))
}

fn match_cfg_test_attr(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'#') {
        return None;
    }
    let n = bytes.len();
    let mut p = start + 1;
    while p < n && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    if bytes.get(p) != Some(&b'[') {
        return None;
    }
    let content_start = p + 1;
    let mut q = content_start;
    let mut depth = 1usize;
    while q < n && depth > 0 {
        if let Some(next) = skip_comment_or_literal(bytes, q) {
            q = next;
            continue;
        }
        match bytes[q] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        q += 1;
    }
    if depth != 0 {
        return None;
    }
    let compact: String = bytes[content_start..q - 1]
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .map(char::from)
        .collect();
    (compact == "cfg(test)").then_some(q)
}

fn skip_any_attr(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'#') {
        return None;
    }
    let n = bytes.len();
    let mut p = start + 1;
    while p < n && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    if bytes.get(p) != Some(&b'[') {
        return None;
    }
    p += 1;
    let mut depth = 1usize;
    while p < n && depth > 0 {
        if let Some(next) = skip_comment_or_literal(bytes, p) {
            p = next;
            continue;
        }
        match bytes[p] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        p += 1;
    }
    (depth == 0).then_some(p)
}

fn strip_cfg_test_blocks(src: &str) -> String {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    while i < n {
        if let Some(next) = skip_comment_or_literal(bytes, i) {
            out.push_str(&src[i..next]);
            i = next;
            continue;
        }
        if let Some(mut j) = match_cfg_test_attr(bytes, i) {
            loop {
                while j < n && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if let Some(next) = skip_comment_or_literal(bytes, j) {
                    j = next;
                } else if let Some(next) = skip_any_attr(bytes, j) {
                    j = next;
                } else {
                    break;
                }
            }
            let mut brace_depth = 0usize;
            while j < n {
                if let Some(next) = skip_comment_or_literal(bytes, j) {
                    j = next;
                    continue;
                }
                match bytes[j] {
                    b'{' => {
                        brace_depth += 1;
                        j += 1;
                    }
                    b'}' => {
                        j += 1;
                        if brace_depth > 0 {
                            brace_depth -= 1;
                            if brace_depth == 0 {
                                break;
                            }
                        }
                    }
                    b';' if brace_depth == 0 => {
                        j += 1;
                        break;
                    }
                    _ => j += 1,
                }
            }
            out.push('\n');
            i = j;
            continue;
        }
        let ch_len = src[i..].chars().next().expect("valid utf8 char").len_utf8();
        out.push_str(&src[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn contains_unsafe_token(src: &str) -> bool {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    while i < n {
        if let Some(next) = skip_comment_or_literal(bytes, i) {
            i = next;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let mut j = i + 1;
            while j < n && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if &bytes[i..j] == b"unsafe" {
                return true;
            }
            i = j;
            continue;
        }
        i += 1;
    }
    false
}

fn collect_prod_std_net_files(root: &Path, krate: &str) -> BTreeSet<String> {
    let src_root = root.join("crates").join(krate).join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_root, &mut files);
    files.sort();
    let mut matched = BTreeSet::new();
    for path in files {
        if is_test_only_src_file(&src_root, &path) {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read rs file");
        let prod = strip_cfg_test_blocks(&text);
        if prod.contains("std::net") {
            matched.insert(rel_path_unix(root, &path));
        }
    }
    matched
}

/// Ratchet guard for Issue #113 Phase 2d: ensures pure crates stay at 0
/// `std::net` references and no new file in the workspace introduces
/// `std::net` outside the shrinking Phase 2d removal allowlist.
#[test]
fn production_std_net_ratchet_matches_phase2d_allowlist() {
    let root = repo_root();

    for pure in [
        "spawn-cas",
        "spawn-host",
        "spawn-codegraph",
        "spawn-kdf",
        "spawn-hc",
        "ghostty-vt",
        "spawn-node-proto",
    ] {
        let found = collect_prod_std_net_files(&root, pure);
        assert!(
            found.is_empty(),
            "pure crate {pure} must not reference std::net in production code: {found:?}"
        );
    }

    let core_found = collect_prod_std_net_files(&root, "spawn-core");
    let core_allowed: BTreeSet<String> = ["crates/spawn-core/src/bridge/config.rs"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert!(
        core_found.is_subset(&core_allowed),
        "spawn-core introduced disallowed production std::net files (allowed subset {core_allowed:?}): {core_found:?}"
    );

    let exact_allowlist: [(&str, &[&str]); 4] = [
        (
            "spawn-cli",
            &[
                // PR #395 added loopback admin bridge HTTP/1.1 transport in integrate/remote.rs.
                "crates/spawn-cli/src/integrate/remote.rs",
                "crates/spawn-cli/src/serve.rs",
                // PR #460 added WebSocket observe attach upgrade and per-peer IpAddr/TcpStream slots.
                "crates/spawn-cli/src/serve/attach.rs",
                // PR #299 added direct TcpListener transport and Forwarded IP checks under serve/.
                "crates/spawn-cli/src/serve/device_auth.rs",
                "crates/spawn-cli/src/serve/transport.rs",
            ],
        ),
        ("spawn-jev", &["crates/spawn-jev/src/lib.rs"]),
        (
            "spawn-node-gateway",
            &[
                // PR #395 added loopback admin bridge HTTP listener in admin.rs.
                "crates/spawn-node-gateway/src/admin.rs",
                "crates/spawn-node-gateway/src/config.rs",
                "crates/spawn-node-gateway/src/gateway.rs",
                "crates/spawn-node-gateway/src/http.rs",
                "crates/spawn-node-gateway/src/limits.rs",
                "crates/spawn-node-gateway/src/main.rs",
            ],
        ),
        ("spawn-postgres", &["crates/spawn-postgres/src/host.rs"]),
    ];

    for (krate, expected) in exact_allowlist {
        let want: BTreeSet<String> = expected.iter().map(|p| (*p).to_string()).collect();
        let got = collect_prod_std_net_files(&root, krate);
        assert_eq!(
            got, want,
            "production std::net ratchet mismatch for {krate}; Phase 2d deletions must update dependency_guard.rs explicitly and additions are forbidden"
        );
    }
}

#[test]
fn standalone_gate_crates_are_absent_from_workspace_metadata() {
    let root = repo_root();
    let manifest = fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let members = parse_workspace_member_crates(&manifest);
    assert_eq!(
        members.len(),
        12,
        "ADR-011 workspace must contain 12 crates"
    );

    let output = Command::new("cargo")
        .current_dir(&root)
        .args([
            "metadata",
            "--offline",
            "--locked",
            "--no-deps",
            "--format-version",
            "1",
        ])
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse cargo metadata JSON");
    let names: BTreeSet<&str> = metadata["packages"]
        .as_array()
        .expect("metadata packages array")
        .iter()
        .map(|package| package["name"].as_str().expect("package name"))
        .collect();
    assert_eq!(
        names.len(),
        12,
        "metadata must describe exactly 12 workspace packages"
    );

    let lock = fs::read_to_string(root.join("Cargo.lock")).expect("read Cargo.lock");
    let graph = parse_cargo_lock(&lock);
    for removed in ["spawn-sandbox", "spawn-check", "spawn-gate"] {
        assert!(
            !members.contains(removed),
            "{removed} remains a workspace member"
        );
        assert!(
            !names.contains(removed),
            "{removed} remains in cargo metadata"
        );
        assert!(
            !graph.contains_key(removed),
            "{removed} remains in Cargo.lock"
        );
    }

    let host_manifest = fs::read_to_string(root.join("crates/spawn-host/Cargo.toml"))
        .expect("read spawn-host Cargo.toml");
    assert!(
        !direct_dependencies_section(&host_manifest).contains("spawn-sandbox"),
        "spawn-host must have no direct spawn-sandbox edge"
    );
    assert!(
        !transitive_deps(&graph, "spawn-host").contains("spawn-sandbox"),
        "spawn-host must have no transitive spawn-sandbox edge"
    );
}

struct SafeCratePolicy {
    name: &'static str,
    entry_files: &'static [&'static str],
    require_missing_docs: bool,
}

const SAFE_WORKSPACE_CRATES: [SafeCratePolicy; 11] = [
    SafeCratePolicy {
        name: "spawn-core",
        entry_files: &["lib.rs"],
        require_missing_docs: true,
    },
    SafeCratePolicy {
        name: "spawn-postgres",
        entry_files: &["lib.rs"],
        require_missing_docs: true,
    },
    SafeCratePolicy {
        name: "spawn-host",
        entry_files: &["lib.rs"],
        require_missing_docs: true,
    },
    SafeCratePolicy {
        name: "spawn-node-proto",
        entry_files: &["lib.rs"],
        require_missing_docs: true,
    },
    SafeCratePolicy {
        name: "spawn-cas",
        entry_files: &["lib.rs"],
        require_missing_docs: true,
    },
    SafeCratePolicy {
        name: "spawn-kdf",
        entry_files: &["lib.rs"],
        require_missing_docs: true,
    },
    SafeCratePolicy {
        name: "spawn-codegraph",
        entry_files: &["lib.rs"],
        require_missing_docs: true,
    },
    SafeCratePolicy {
        name: "spawn-jev",
        entry_files: &["lib.rs"],
        require_missing_docs: true,
    },
    SafeCratePolicy {
        name: "spawn-node-gateway",
        entry_files: &["lib.rs", "main.rs"],
        require_missing_docs: true,
    },
    SafeCratePolicy {
        name: "spawn-hc",
        entry_files: &["main.rs"],
        require_missing_docs: true,
    },
    SafeCratePolicy {
        name: "spawn-cli",
        entry_files: &["main.rs"],
        require_missing_docs: false,
    },
];

const UNSAFE_EXEMPT_WORKSPACE_CRATES: [&str; 1] = ["ghostty-vt"];

fn parse_workspace_member_crates(manifest: &str) -> BTreeSet<String> {
    let mut members = BTreeSet::new();
    let mut in_workspace = false;
    let mut in_members = false;
    for raw_line in manifest.lines() {
        let trimmed = raw_line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        let chunk = if in_members {
            trimmed
        } else if trimmed.starts_with('[') {
            in_workspace = trimmed == "[workspace]";
            continue;
        } else if in_workspace
            && let Some((key, rhs)) = trimmed.split_once('=')
            && key.trim() == "members"
        {
            let after_open = rhs
                .trim()
                .strip_prefix('[')
                .expect("workspace members must be a TOML array");
            in_members = true;
            after_open
        } else {
            continue;
        };

        let (body, closed) = if let Some((before_close, _)) = chunk.split_once(']') {
            (before_close, true)
        } else {
            (chunk, false)
        };
        for item in body.split(',') {
            let entry = item.trim();
            if entry.is_empty() {
                continue;
            }
            let unquoted = entry
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .expect("quoted workspace member path");
            let krate = unquoted
                .strip_prefix("crates/")
                .expect("workspace member must live under crates/");
            assert!(
                !krate.is_empty() && !krate.contains('/'),
                "unexpected workspace member path {unquoted}"
            );
            assert!(
                members.insert(krate.to_string()),
                "duplicate workspace member {krate}"
            );
        }
        if closed {
            in_members = false;
            break;
        }
    }
    assert!(!in_members, "unterminated workspace members array");
    assert!(!members.is_empty(), "expected non-empty workspace members");
    members
}

fn discover_crates_dir_packages(root: &Path) -> BTreeSet<String> {
    let mut crates = BTreeSet::new();
    for entry in fs::read_dir(root.join("crates")).expect("read crates directory") {
        let entry = entry.expect("crates dir entry");
        let path = entry.path();
        if entry.file_type().expect("crates entry file type").is_dir()
            && path.join("Cargo.toml").is_file()
        {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .expect("utf-8 crate directory name")
                .to_string();
            crates.insert(name);
        }
    }
    crates
}

fn assert_safe_crate_policy(root: &Path, policy: &SafeCratePolicy) {
    let krate = policy.name;
    let src_root = root.join("crates").join(krate).join("src");
    for root_file in ["lib.rs", "main.rs"] {
        if src_root.join(root_file).exists() {
            assert!(
                policy.entry_files.contains(&root_file),
                "{krate}/src/{root_file} exists and must be listed in SAFE_WORKSPACE_CRATES"
            );
        }
    }
    for entry in policy.entry_files {
        let entry_src = fs::read_to_string(src_root.join(entry)).expect("read crate entry file");
        assert!(
            entry_src
                .lines()
                .any(|line| line.trim() == "#![forbid(unsafe_code)]"),
            "{krate}/src/{entry} must declare #![forbid(unsafe_code)]"
        );
        if policy.require_missing_docs {
            assert!(
                entry_src
                    .lines()
                    .any(|line| line.trim() == "#![warn(missing_docs)]"),
                "{krate}/src/{entry} must declare #![warn(missing_docs)]"
            );
        }
    }
    let mut files = Vec::new();
    collect_rs_files(&src_root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "expected files under {krate}/src");
    for path in files {
        if is_test_only_src_file(&src_root, &path) {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read src file");
        let prod = strip_cfg_test_blocks(&text);
        assert!(
            !contains_unsafe_token(&prod),
            "{} must contain zero non-test unsafe blocks/items",
            rel_path_unix(root, &path)
        );
    }
}

/// Issue #98 boundary guard: every safe workspace crate (library crates,
/// `spawn-node-gateway` lib + bin, `spawn-hc`, and `spawn-cli`) declares
/// `#![forbid(unsafe_code)]`, `#![warn(missing_docs)]` where required, and
/// contains zero non-test `unsafe` tokens in `src/`.
#[test]
fn pure_crates_forbid_unsafe_code() {
    let root = repo_root();
    for policy in &SAFE_WORKSPACE_CRATES {
        assert_safe_crate_policy(&root, policy);
    }
}

/// Issue #98 completeness guard: every workspace member crate under `crates/`
/// except `ghostty-vt` (explicit C FFI bridge) is covered by
/// [`SAFE_WORKSPACE_CRATES`], preventing future crates from bypassing the lock.
#[test]
fn workspace_safe_crate_guard_covers_all_non_exempt_members() {
    let root = repo_root();
    let manifest = fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let manifest_members = parse_workspace_member_crates(&manifest);
    let dir_packages = discover_crates_dir_packages(&root);
    assert_eq!(
        manifest_members, dir_packages,
        "workspace Cargo.toml members must match crate directories under crates/"
    );

    let mut guarded = BTreeSet::new();
    for policy in &SAFE_WORKSPACE_CRATES {
        assert!(
            guarded.insert(policy.name.to_string()),
            "duplicate entry in SAFE_WORKSPACE_CRATES: {}",
            policy.name
        );
    }

    let exempt: BTreeSet<String> = UNSAFE_EXEMPT_WORKSPACE_CRATES
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    assert!(
        guarded.is_disjoint(&exempt),
        "guarded and exempt crate sets must be disjoint"
    );
    assert!(
        exempt.is_subset(&manifest_members),
        "exempt crates must exist in workspace members"
    );

    let expected_safe: BTreeSet<String> = manifest_members.difference(&exempt).cloned().collect();
    assert_eq!(
        guarded, expected_safe,
        "every non-exempt workspace crate must be covered by SAFE_WORKSPACE_CRATES"
    );
}

const RETIRED_PURGE1_FILES: [&str; 8] = [
    "crates/spawn-host/src/git.rs",
    "crates/spawn-host/src/d6_cutover.rs",
    "crates/spawn-host/tests/d6_layer0_cutover.rs",
    "crates/spawn-cli/src/storage_cutover.rs",
    "crates/spawn-cli/tests/storage_cutover.rs",
    "crates/spawn-cli/src/workspace_backend.rs",
    "crates/spawn-cas/src/legacy.rs",
    "docs/direct-d6-cutover-and-sunset.md",
];

const BANNED_PURGE1_IDENTS: [&str; 4] = [
    "GitWorkspace",
    "d6_cutover",
    "storage_cutover",
    "ProjectCutover",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum RustToken<'a> {
    Ident(&'a str),
    ColonColon,
    LBrace,
    RBrace,
    Comma,
    Other,
}

fn rust_tokens(src: &str) -> Vec<RustToken<'_>> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < n {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if let Some(next) = skip_comment_or_literal(bytes, i) {
            i = next;
            continue;
        }
        if bytes[i] == b'r'
            && bytes.get(i + 1) == Some(&b'#')
            && bytes
                .get(i + 2)
                .is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_')
        {
            let start = i + 2;
            let mut j = start + 1;
            while j < n && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            tokens.push(RustToken::Ident(&src[start..j]));
            i = j;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let mut j = i + 1;
            while j < n && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            tokens.push(RustToken::Ident(&src[i..j]));
            i = j;
            continue;
        }
        if bytes[i] == b':' && bytes.get(i + 1) == Some(&b':') {
            tokens.push(RustToken::ColonColon);
            i += 2;
            continue;
        }
        let tok = match bytes[i] {
            b'{' => RustToken::LBrace,
            b'}' => RustToken::RBrace,
            b',' => RustToken::Comma,
            _ => RustToken::Other,
        };
        tokens.push(tok);
        i += 1;
    }
    tokens
}

fn skip_brace_group(tokens: &[RustToken<'_>], lbrace: usize) -> usize {
    let mut depth = 0usize;
    let mut idx = lbrace;
    while idx < tokens.len() {
        match tokens[idx] {
            RustToken::LBrace => depth += 1,
            RustToken::RBrace => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return idx + 1;
                }
            }
            _ => {}
        }
        idx += 1;
    }
    tokens.len()
}

fn group_imports_ident(tokens: &[RustToken<'_>], lbrace: usize, target: &str) -> bool {
    let mut idx = lbrace + 1;
    let mut at_item_start = true;
    while idx < tokens.len() {
        match tokens[idx] {
            RustToken::RBrace => return false,
            RustToken::Comma => {
                at_item_start = true;
                idx += 1;
            }
            RustToken::Ident(name) => {
                if at_item_start && name == target {
                    return true;
                }
                at_item_start = false;
                idx += 1;
            }
            RustToken::LBrace => {
                if at_item_start && group_imports_ident(tokens, idx, target) {
                    return true;
                }
                at_item_start = false;
                idx = skip_brace_group(tokens, idx);
            }
            RustToken::ColonColon | RustToken::Other => {
                at_item_start = false;
                idx += 1;
            }
        }
    }
    false
}

fn references_module_under_roots(tokens: &[RustToken<'_>], roots: &[&str], module: &str) -> bool {
    for (i, token) in tokens.iter().enumerate() {
        let RustToken::Ident(root) = token else {
            continue;
        };
        if !roots.contains(root) || tokens.get(i + 1) != Some(&RustToken::ColonColon) {
            continue;
        }
        match tokens.get(i + 2) {
            Some(RustToken::Ident(name)) if *name == module => return true,
            Some(RustToken::LBrace) if group_imports_ident(tokens, i + 2, module) => return true,
            _ => {}
        }
    }
    false
}

fn first_banned_ident(tokens: &[RustToken<'_>], banned: &[&'static str]) -> Option<&'static str> {
    tokens.iter().find_map(|tok| match tok {
        RustToken::Ident(ident) => banned.iter().copied().find(|name| name == ident),
        _ => None,
    })
}

fn declares_mod(tokens: &[RustToken<'_>], module: &str) -> bool {
    tokens.windows(2).any(|w| {
        matches!(
            w,
            [RustToken::Ident("mod"), RustToken::Ident(name)] if *name == module
        )
    })
}

fn purge1_deletion_ratchet_violation(rel: &str, src: &str) -> Option<&'static str> {
    let tokens = rust_tokens(src);
    if let Some(hit) = first_banned_ident(&tokens, &BANNED_PURGE1_IDENTS) {
        return Some(hit);
    }
    if references_module_under_roots(&tokens, &["spawn_host"], "git") {
        return Some("spawn_host::git");
    }
    if rel.starts_with("crates/spawn-host/src/") && declares_mod(&tokens, "git") {
        return Some("mod git");
    }
    if rel.starts_with("crates/spawn-host/")
        && references_module_under_roots(&tokens, &["crate", "super"], "git")
    {
        return Some("crate::git / super::git");
    }
    None
}

#[test]
fn git_module_boundary_ratchet_is_enforced() {
    let root = repo_root();
    assert!(
        !root.join("crates/spawn-host/src/git").exists(),
        "crates/spawn-host/src/git directory was permanently deleted in Purge-1 and must not be reintroduced"
    );
    for rel in RETIRED_PURGE1_FILES {
        let path = root.join(rel);
        assert!(
            !path.exists(),
            "{rel} was permanently deleted in Purge-1 and must not be reintroduced"
        );
    }

    let crates_dir = root.join("crates");
    let mut rs_files = Vec::new();
    collect_rs_files(&crates_dir, &mut rs_files);
    rs_files.sort();
    assert!(!rs_files.is_empty(), "expected .rs files under crates/");

    for path in rs_files {
        let rel = rel_path_unix(&root, &path);
        if rel == "crates/spawn-core/tests/dependency_guard.rs" {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read crate .rs file");
        assert_eq!(
            purge1_deletion_ratchet_violation(&rel, &text),
            None,
            "{rel} must contain zero references to permanently removed legacy git/cutover items"
        );
    }
}

#[test]
fn git_module_boundary_ratchet_catches_bypasses_without_false_positives() {
    let host_bypasses = [
        ("use crate::GitWorkspace;", "GitWorkspace"),
        (
            "use crate::d6_cutover::reconcile_refs_journal;",
            "d6_cutover",
        ),
        ("use crate::ProjectCutover;", "ProjectCutover"),
        ("use crate::git;", "crate::git / super::git"),
        ("use crate::git::GitWorkspace;", "GitWorkspace"),
        ("use crate::git::helper;", "crate::git / super::git"),
        ("use crate::git as legacy_git;", "crate::git / super::git"),
        ("use crate::{git};", "crate::git / super::git"),
        ("use crate::{git_process, git};", "crate::git / super::git"),
        ("use crate::{{git}};", "crate::git / super::git"),
        ("use super::git::Foo;", "crate::git / super::git"),
        ("use super::{foo, git};", "crate::git / super::git"),
        ("use super::super::git;", "crate::git / super::git"),
        ("use crate::r#git;", "crate::git / super::git"),
        ("mod git;", "mod git"),
        ("pub mod git;", "mod git"),
        ("pub(crate) mod git;", "mod git"),
        ("mod git { pub struct NewName; }", "mod git"),
        ("pub mod r#git;", "mod git"),
        (
            "#[cfg(test)]\nmod tests { use super::git; }",
            "crate::git / super::git",
        ),
    ];
    for (sample, expected) in host_bypasses {
        assert_eq!(
            purge1_deletion_ratchet_violation("crates/spawn-host/src/lib.rs", sample),
            Some(expected),
            "expected spawn-host deletion ratchet to reject: {sample}"
        );
    }

    let host_allowed = [
        "pub mod git_border;",
        "pub mod git_process;",
        "// mod git;\n",
        "use crate::git_process::git_command;",
        "use crate::git_border::{BorderRefTarget, GitBorderAdapter};",
        "use crate::{git_process::git_command, git_border::ImportReport};",
        "use crate::{git_process as git};",
        "// use crate::git;\n// GitWorkspace\nlet cmd = git_command(\"git\");",
    ];
    for sample in host_allowed {
        assert_eq!(
            purge1_deletion_ratchet_violation("crates/spawn-host/src/lib.rs", sample),
            None,
            "unexpected false positive in spawn-host deletion ratchet for: {sample}"
        );
    }

    let cli_bypasses = [
        ("use spawn_host::git;", "spawn_host::git"),
        ("use spawn_host::git::Foo;", "spawn_host::git"),
        ("use spawn_host::git as host_git;", "spawn_host::git"),
        ("use spawn_host::{git, git_command};", "spawn_host::git"),
        (
            "use spawn_host::{git_command, git::Foo};",
            "spawn_host::git",
        ),
        ("use spawn_host::GitWorkspace;", "GitWorkspace"),
        ("fn f(w: GitWorkspace) { let _ = w; }", "GitWorkspace"),
        ("mod storage_cutover;", "storage_cutover"),
        ("use spawn_host::d6_cutover;", "d6_cutover"),
        ("let _c = ProjectCutover::new();", "ProjectCutover"),
        (
            "#[cfg(test)]\nmod tests { use spawn_host::GitWorkspace; }",
            "GitWorkspace",
        ),
        (
            "#[cfg(test)]\nmod tests { use spawn_host::git; }",
            "spawn_host::git",
        ),
    ];
    for (sample, expected) in cli_bypasses {
        assert_eq!(
            purge1_deletion_ratchet_violation("crates/spawn-cli/src/lib.rs", sample),
            Some(expected),
            "expected crates deletion ratchet to reject: {sample}"
        );
    }

    let cli_allowed = [
        "use spawn_host::git_command;",
        "use spawn_host::{git_command, test_git_command};",
        "use spawn_host::git_border::GitBorderAdapter;",
        "let store = spawn_host::LocalWorkspaceStore::d6(\"p\", root, opts);",
        "use crate::sources::git;",
        "// storage_cutover GitWorkspace d6_cutover ProjectCutover spawn_host::git",
    ];
    for sample in cli_allowed {
        assert_eq!(
            purge1_deletion_ratchet_violation("crates/spawn-cli/src/lib.rs", sample),
            None,
            "unexpected false positive in crates deletion ratchet for: {sample}"
        );
    }
}
