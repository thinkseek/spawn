//! Phase-13 executable `.intent` spec-net oracle tests for production invariants:
//! boundary-matcher-slash-normalization-and-wildcard-precedence,
//! discovered-terminal-metadata-redaction, and
//! pool-idle-probe-home-store-reuse-and-preflight-fsmonitor.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real source contracts and real `spawn-core` behavior.
#[path = "common/intent_spec_net.rs"]
mod intent_spec_net;

use intent_spec_net::{
    assert_absent_all, assert_contains_all, assert_new_specs_reject_mutations, assert_rule_map,
    read_normalized, repo_root, verify_new_specs,
};

use spawn_core::agent_events::{
    DiscoveryConfidence, SessionAttachment, SessionDiscoveryMethod, SessionDiscoveryStatus,
    SessionFileFormat, TerminalTelemetrySummary,
};
use spawn_core::feature_coverage::{
    BoundaryPolicy, CompiledBoundary, ExclusionRule, match_exclusion,
};
use spawn_core::port::AgentStatus;
use spawn_core::tui::{DiscoveredTerminal, ExitCause, TerminalLiveState, TerminalOrigin};
use std::collections::BTreeMap;
use std::path::Path;

const NEW_SPECS: [(&str, &str); 3] = [
    (
        "spec/intent/boundary-matcher-slash-normalization-and-wildcard-precedence.intent",
        "boundary-matcher-slash-normalization-and-wildcard-precedence",
    ),
    (
        "spec/intent/discovered-terminal-metadata-redaction.intent",
        "discovered-terminal-metadata-redaction",
    ),
    (
        "spec/intent/pool-idle-probe-home-store-reuse-and-preflight-fsmonitor.intent",
        "pool-idle-probe-home-store-reuse-and-preflight-fsmonitor",
    ),
];
#[rustfmt::skip]
const BOUNDARY_HOLDS: &[&[&str]] = &[
    &["p_matcher_agreement", "p_source_contract", "p_behavioral_oracle"],
    &["p_empty_segment_rejection", "p_source_contract", "p_behavioral_oracle"],
    &["p_double_slash_glob", "p_source_contract", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const BOUNDARY_MUST_NOT: &[&[&str]] = &[
    &["c_shallow_trim"],
    &["c_empty_segment_accept"],
    &["c_star_literal_shadow"],
];
#[rustfmt::skip]
const REDACTION_HOLDS: &[&[&str]] = &[
    &["p_redact_metadata_secrets", "p_cli_ls_redacts", "p_behavioral_oracle"],
    &["p_cli_ls_redacts", "p_behavioral_oracle"],
    &["p_host_and_bridge_redact", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const REDACTION_MUST_NOT: &[&[&str]] = &[
    &["c_secret_leak"],
    &["c_inline_sanitize"],
    &["c_unredacted_discovery"],
];
#[rustfmt::skip]
const POOL_HOME_PREFLIGHT_HOLDS: &[&[&str]] = &[
    &["p_pool_zero_io_evict", "p_behavioral_oracle"],
    &["p_home_store_reuse", "p_behavioral_oracle"],
    &["p_preflight_fsmonitor", "p_handoff_nofollow", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const POOL_HOME_PREFLIGHT_MUST_NOT: &[&[&str]] = &[
    &["c_pool_drop_probe"],
    &["c_home_reopen"],
    &["c_fsmonitor_or_symlink"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/boundary-matcher-slash-normalization-and-wildcard-precedence.intent" => (BOUNDARY_HOLDS, BOUNDARY_MUST_NOT),
        "spec/intent/discovered-terminal-metadata-redaction.intent" => (REDACTION_HOLDS, REDACTION_MUST_NOT),
        "spec/intent/pool-idle-probe-home-store-reuse-and-preflight-fsmonitor.intent" => (POOL_HOME_PREFLIGHT_HOLDS, POOL_HOME_PREFLIGHT_MUST_NOT),
        other => panic!("unexpected spec {other}"),
    }
}
#[test]
fn phase13_new_specs_verify_and_anchor_every_rule() {
    verify_new_specs(&NEW_SPECS, |label, node| {
        let (holds, must_nots) = witness_maps(label);
        assert_rule_map(label, node, holds, must_nots);
    });
}

#[test]
fn phase13_specs_reject_adversarial_mutations_for_every_witness() {
    assert_new_specs_reject_mutations(&NEW_SPECS);
}

#[rustfmt::skip]
fn assert_boundary_matcher_source(root: &Path) {
    let rel = "crates/spawn-core/src/feature_coverage.rs";
    let coverage = read_normalized(root, rel);
    assert_contains_all(
        &coverage,
        rel,
        &[
            r"pub fn match_exclusion(&self, path: &str) -> Option<&'a ExclusionRule> { let normalized = normalize_match_slashes(path); let trimmed = normalized.as_ref(); let basename = trimmed.rsplit('/').next().unwrap_or(trimmed); self.rules .iter() .find_map(|(rule, pat)| pat.matches(trimmed, basename).then_some(*rule)) }",
            r"pub fn match_directory_exclusion(&self, dir_rel: &str) -> Option<&'a ExclusionRule> { let normalized = normalize_match_slashes(dir_rel); self.rules .iter() .find_map(|(rule, pat)| pat.matches_dir(normalized.as_ref()).then_some(*rule)) }",
            r#"fn normalize_match_slashes(raw: &str) -> Cow<'_, str> { let trimmed = raw.trim_matches('/'); if trimmed.contains("//") { Cow::Owned( trimmed .split('/') .filter(|part| !part.is_empty()) .collect::<Vec<_>>() .join("/"), ) } else { Cow::Borrowed(trimmed)"#,
            r"pub fn match_exclusion<'a>(policy: &'a BoundaryPolicy, path: &str) -> Option<&'a ExclusionRule> { let normalized = normalize_match_slashes(path); let trimmed = normalized.as_ref(); policy .exclusions .iter() .find(|rule| valid_boundary_pattern(&rule.pattern) && glob_matches(&rule.pattern, trimmed))",
            r"let pattern_norm = normalize_match_slashes(pattern);",
            r"let path_norm = normalize_match_slashes(path);",
            r"if pi < p.len() && p[pi] == *qmark { pi += 1; ti += 1; } else if pi < p.len() && p[pi] == *star { star_idx = Some(pi); match_idx = ti; pi += 1; } else if pi < p.len() && p[pi] == t[ti] { pi += 1; ti += 1; }",
        ],
    );
    let rel = "crates/spawn-core/src/feature_coverage_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_all(
        &tests,
        rel,
        &[
            r#"fn compiled_and_free_boundary_matchers_agree_on_normalized_patterns_and_paths() { let patterns = [ "a//**", "a/**/b", "**/x", "**/x/**", "**/*", "**/?", "a/**", "a/b", "/a/**", "a/", ]; let paths = [ "a", "a/b", "a/x", "a/x/b", "a//b", "/a/b/", "a/b/c", "x", "**", "a/**", "", ];"#,
            r#"fn boundary_matchers_normalize_slashes_and_reject_empty_segment_rules() { let invalid = boundary_with(&["a//**"]); let compiled = CompiledBoundary::new(&invalid); for path in ["a", "a/x", "/a/x/"] { assert!(compiled.match_exclusion(path).is_none()); assert!(match_exclusion(&invalid, path).is_none()); } assert!(glob_matches("a//**", "a") && glob_matches("a//**", "a/x")); assert!(glob_matches("**/*", "a/**"));"#,
            r#"fn glob_matches_handles_double_slash_before_trailing_double_star() { assert!(glob_matches("a//**", "a")); assert!(!glob_matches("a//**", "b"));"#,
        ],
    );
}
#[rustfmt::skip]
fn boundary_policy(patterns: &[&str]) -> BoundaryPolicy {
    let mut policy = BoundaryPolicy::default_generic_boundary("test");
    policy.exclusions = patterns
        .iter()
        .enumerate()
        .map(|(index, pattern)| ExclusionRule {
            id: format!("rule-{index}"),
            pattern: (*pattern).to_string(),
            category: "test".to_string(),
            reason: "test".to_string(),
        })
        .collect();
    policy
}
#[rustfmt::skip]
fn assert_boundary_matcher_behavior() {
    for (pattern, path, matched) in [
        ("a*", "a*b", true),
        ("**/x", "/x/", true),
        ("a/**/b", "/a//x/b/", true),
        ("a/**/b", "a/b", true),
        ("a/**/b", "a/y/c", false),
        ("a//**", "a", false),
        ("a//**", "a/x", false),
    ] {
        let policy = boundary_policy(&[pattern]);
        let compiled = CompiledBoundary::new(&policy);
        assert_eq!(compiled.match_exclusion(path).is_some(), matched, "compiled {pattern:?} vs {path:?}");
        assert_eq!(match_exclusion(&policy, path).is_some(), matched, "free {pattern:?} vs {path:?}");
    }
    let policy = boundary_policy(&["a/**/b", "**/x"]);
    let compiled = CompiledBoundary::new(&policy);
    for path in ["a/b", "a/x/b", "a//x/b", "/a/x/b/", "x", "/x/", "a/x"] {
        assert_eq!(
            compiled.match_exclusion(path).map(|rule| rule.id.as_str()),
            match_exclusion(&policy, path).map(|rule| rule.id.as_str()),
            "path {path:?}"
        );
    }
}
// ===========================================================================
// Spec 39: Discovered terminal metadata redaction
// ===========================================================================
#[rustfmt::skip]
fn assert_redact_metadata_core(root: &Path) {
    let rel = "crates/spawn-core/src/tui.rs";
    let tui = read_normalized(root, rel);
    assert_contains_all(
        &tui,
        rel,
        &[
            r"pub fn redact_metadata(&mut self) { let clean = |raw: &str| sanitize_metadata_field(raw, MAX_METADATA_FIELD_CHARS); let clean_opt = |value: &mut Option<String>, cap: usize| { if let Some(text) = value { *text = sanitize_metadata_field(text, cap); } }; clean_opt(&mut self.driver_kind, MAX_TUI_TITLE_CHARS); self.address = sanitize_metadata_field(&self.address, MAX_TUI_TITLE_CHARS); clean_opt(&mut self.machine, MAX_TUI_TITLE_CHARS); self.name = self.name.as_deref().map(sanitize_title); self.cwd = clean(&self.cwd); self.title = sanitize_title(&self.title); self.argv = self.argv.iter().map(|arg| clean(arg)).collect(); self.labels = self .labels .iter() .map(|(key, value)| (clean(key), clean(value))) .collect(); self.agent = self .agent .as_deref() .map(sanitize_title) .filter(|s| !s.is_empty()); self.current_activity = self .current_activity .as_deref() .map(|s| sanitize_title(s).chars().take(120).collect()) .filter(|s: &String| !s.is_empty()); self.screen_preview = self .screen_preview .as_deref() .and_then(sanitize_screen_preview);",
            r"match &mut self.origin { TerminalOrigin::SpawnManaged { owner_session, terminal_name, workspace, } => { *owner_session = sanitize_metadata_field(owner_session, MAX_TUI_TITLE_CHARS); *terminal_name = sanitize_metadata_field(terminal_name, MAX_TUI_TITLE_CHARS); clean_opt(workspace, MAX_METADATA_FIELD_CHARS); } TerminalOrigin::External {} => {} }",
            r"if let TerminalLiveState::Exited { cause: ExitCause::Lost { reason: Some(reason), }, } = &mut self.state { *reason = clean(reason); }",
            r"if let Some(session) = &mut self.session { session.path = clean(&session.path); clean_opt(&mut session.native_session_id, MAX_TUI_TITLE_CHARS); clean_opt(&mut session.cwd, MAX_METADATA_FIELD_CHARS); }",
            r"if let Some(telemetry) = &mut self.telemetry { clean_opt(&mut telemetry.active_command, MAX_METADATA_FIELD_CHARS); if let crate::agent_events::SessionDiscoveryStatus::ReadFailed { reason } = &mut telemetry.discovery_status { *reason = clean(reason); } }",
        ],
    );
    let rel = "crates/spawn-node-proto/tests/node_protocol_v1.rs";
    let protocol = read_normalized(root, rel);
    assert_contains_all(
        &protocol,
        rel,
        &[
            r"fn discovered_terminal_metadata_redacts_embedded_secrets() {",
            r#"let discovered = summary.to_discovered("n1"); let encoded = serde_json::to_string(&discovered).unwrap(); assert!(encoded.contains("[redacted]"), "{encoded}"); for leaked in [secret, "pw-secret"] { assert!(!encoded.contains(leaked), "leaked {leaked:?}: {encoded}");"#,
        ],
    );
}
#[rustfmt::skip]
fn assert_cli_ls_redaction(root: &Path) {
    let rel = "crates/spawn-cli/src/agent_cmd.rs";
    let cli = read_normalized(root, rel);
    assert_contains_all(&cli, rel, &[r"for terminal in &mut terminals { terminal.redact_metadata(); }"]);
}
#[rustfmt::skip]
fn assert_discovery_redaction(root: &Path) {
    let rel = "crates/spawn-host/src/herdr_global.rs";
    let herdr = read_normalized(root, rel);
    assert_contains_all(
        &herdr,
        rel,
        &[
            r"let mut discovered = DiscoveredTerminal { structured_driver: false, driver_kind: None, address, machine,",
            r#"keep: item["keep"].as_bool().unwrap_or(false), }; discovered.redact_metadata(); Ok(Some(discovered))"#,
        ],
    );
    let rel = "crates/spawn-node-proto/src/terminal_bridge.rs";
    let bridge = read_normalized(root, rel);
    assert_contains_all(
        &bridge,
        rel,
        &[
            r"pub fn to_discovered(&self, node_name: &str) -> DiscoveredTerminal {",
            r"let mut discovered = DiscoveredTerminal { structured_driver: self.structured_driver,",
            r"keep: self.keep, }; discovered.redact_metadata(); discovered }",
        ],
    );
}
#[rustfmt::skip]
fn assert_redacted_terminal_behavior() {
    let secret = "sk-ant-0123456789abcdef";
    let url = "https://user:pw-secret@example.com/ws";
    let mut labels = BTreeMap::new();
    labels.insert("spawn.carrier".into(), format!("Bearer tok-{secret}"));
    labels.insert(format!("{secret}.key"), "value".into());
    let mut terminal = DiscoveredTerminal {
        structured_driver: false,
        driver_kind: Some(format!("pty {secret}")),
        address: "t1".into(),
        machine: None,
        name: Some(format!("name {secret}")),
        origin: TerminalOrigin::SpawnManaged {
            owner_session: format!("owner {secret}"),
            terminal_name: "t1".into(),
            workspace: Some(format!("ws {url}")),
        },
        state: TerminalLiveState::Exited {
            cause: ExitCause::Lost { reason: Some(format!("lost {secret}")) },
        },
        cwd: format!("/home/u/{secret}"),
        title: format!("title {secret}"),
        argv: vec!["claude".into(), format!("--api-key={secret}"), url.into()],
        labels,
        cols: 80,
        rows: 24,
        agent: Some(format!("claude {secret}")),
        agent_status: AgentStatus::Idle,
        agent_phase: None,
        current_activity: Some(format!("act {secret}")),
        screen_preview: Some(vec![format!("screen {secret}")]),
        session: Some(SessionAttachment {
            path: format!("/tmp/{secret}/session.jsonl"),
            format: SessionFileFormat::GenericJsonl,
            method: SessionDiscoveryMethod::ProcessOpenFd,
            confidence: DiscoveryConfidence::ExactFd,
            native_session_id: Some(secret.to_string()),
            cwd: Some(format!("{url} {secret}")),
        }),
        telemetry: Some(TerminalTelemetrySummary {
            process_count: 2,
            child_count: 1,
            total_rss_kib: 1024,
            active_command: Some(format!("curl {url} {secret}")),
            discovery_status: SessionDiscoveryStatus::ReadFailed {
                reason: format!("denied {secret}"),
            },
            session_bytes: Some(10),
            session_mtime_ms: Some(20),
        }),
        turn: 0,
        keep: false,
    };
    terminal.redact_metadata();
    let encoded = serde_json::to_string(&terminal).expect("discovered json");
    assert!(encoded.contains("[redacted]"), "{encoded}");
    assert!(!encoded.contains(secret), "leaked {secret:?}: {encoded}");
    assert!(!encoded.contains("pw-secret"), "leaked url password: {encoded}");
    assert!(terminal.labels.keys().all(|key| !key.contains(secret)));
    assert!(terminal.argv.iter().all(|arg| !arg.contains(secret)));
}
// ===========================================================================
// Spec 40: IPC pool zero-I/O probe, home store reuse, preflight fsmonitor
// ===========================================================================
#[rustfmt::skip]
fn assert_ipc_pool_source(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/ipc/mod.rs";
    let pool = read_normalized(root, rel);
    assert_contains_all(
        &pool,
        rel,
        &[
            r"const IDLE_VERIFY_AFTER: Duration = Duration::from_secs(30);",
            r"struct IdleConn { store: PostgresStore, returned_at: Instant, } struct PoolState { idle: Vec<IdleConn>, in_use: usize, }",
            r"pub(crate) struct PoolSlot { pool: Arc<RoleConnPool>, conn: Option<PostgresStore>, reused: bool, broken: AtomicBool, }",
            r"let evict = self.broken.load(Ordering::Acquire) || std::thread::panicking() || conn.as_ref().is_some_and(PostgresStore::is_closed);",
            r"guard.idle.push(IdleConn { store, returned_at: Instant::now(), });",
            r"fn ensure_connected_inner(&mut self, force_probe: bool) -> Result<&PostgresStore, PoolError> { if self.conn.is_none() { for _ in 0..self.pool.max { let popped = { self.pool.lock_state().idle.pop() }; let Some(idle) = popped else { break; }; let needs_probe = force_probe || idle.returned_at.elapsed() >= IDLE_VERIFY_AFTER; if !idle.store.is_closed() && (!needs_probe || idle.store.backend_pid().is_ok()) { self.reused = true; self.conn = Some(idle.store); return Ok(self.conn.as_ref().expect(",
            r"pub(crate) fn age_idle_for_test(&self, age: Duration) { let mut guard = self.lock_state(); for idle in &mut guard.idle { if let Some(earlier) = idle.returned_at.checked_sub(age) { idle.returned_at = earlier; } } }",
            r"let conn = pool .checkout_verified() .map_err(PoolError::status_and_message)?; match op(&conn) { Ok(value) => Ok(value), Err(first_err) => { conn.mark_broken(); let retry_fresh = conn.was_reused() && matches!(first_err, StoreError::Unreachable(_)); drop(conn); if !retry_fresh { return Err((500, first_err.to_string())); } let fresh = pool .checkout_probed() .map_err(PoolError::status_and_message)?; op(&fresh).map_err(|err| { fresh.mark_broken(); (500, err.to_string()) })",
            r"pub(crate) fn with_write<T>( pool: &Arc<RoleConnPool>, op: impl FnOnce(&PostgresStore) -> Result<T, StoreError>, ) -> Result<T, (u16, String)> { let conn = pool .checkout_probed() .map_err(PoolError::status_and_message)?;",
        ],
    );
    let rel = "crates/spawn-cli/src/serve/ipc/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_all(
        &tests,
        rel,
        &[
            r"fn ipc_pool_zero_io_return_idle_probe_and_dead_eviction() {",
            r"// 2. Closed connection is evicted by PoolSlot::drop via zero-I/O is_closed() even without mark_broken().",
            r"let c1 = pool.checkout_verified().unwrap(); assert!(!c1.is_closed()); let pid1 = c1.backend_pid().unwrap(); drop(c1); let c2 = pool.checkout_verified().unwrap(); assert!(c2.was_reused_for_test()); assert_eq!(c2.backend_pid().unwrap(), pid1); assert_eq!(pool.open_conns(), 1); assert_eq!(pool.peak_open_conns(), 1);",
            r"let pid_after_retry = super::with_read(&pool, spawn_postgres::PostgresStore::backend_pid).unwrap(); assert_ne!(pid_after_retry, pid3); assert_eq!(pool.stats(), (0, 1));",
            r"pool.age_idle_for_test(Duration::from_mins(1)); let c4 = pool.checkout_verified().unwrap(); assert!(!c4.was_reused_for_test());",
        ],
    );
}
#[rustfmt::skip]
fn assert_home_store_reuse_source(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/home.rs";
    let home = read_normalized(root, rel);
    assert_contains_all(
        &home,
        rel,
        &[
            r"let nodes = super::merged_nodes(&store); let alerts = crate::alerts::active_window(&store, None).map(|mut rows| { super::retain_active_alerts(&mut rows); rows }); Ok(CoreReads { agents, remote_agents, follow_ups, restarts_24h, now_ms, home_facts, triage, nodes, alerts, })",
        ],
    );
}
#[rustfmt::skip]
fn assert_preflight_git_hardening_source(root: &Path) {
    let rel = "crates/spawn-cli/src/coord_cli/mod.rs";
    let coord = read_normalized(root, rel);
    assert_contains_all(
        &coord,
        rel,
        &[
            r#"pub(crate) fn git_capture_bounded(root: Option<&Path>, args: &[&str], cap: usize) -> Result<Vec<u8>, String> { let (rendered, mut cmd) = (args.join(" "), crate::sources::controller_git()); if let Some(root) = root { cmd.arg("-C").arg(root); } cmd.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "core.attributesFile=/dev/null"]).args(args).stdout(Stdio::piped()).stderr(Stdio::piped());"#,
            r#"if read.is_err() || out.len() > cap { let _ = child.kill(); let _ = child.wait(); let _ = err_reader.join(); return Err(format!("git {rendered}: stdout is over {cap} bytes")); }"#,
        ],
    );
    let rel = "crates/spawn-cli/src/coord_cli/preflight.rs";
    let preflight = read_normalized(root, rel);
    assert_contains_all(
        &preflight,
        rel,
        &[
            r"fn git_capture(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> { super::git_capture_bounded(Some(root), args, MAX_REGISTRY_BYTES) }",
            r#"let args = [ "diff", "--no-ext-diff", "--name-only", "-z", "--diff-filter=ACMR", "--end-of-options", &spec, ]; let diff = git_capture(root, &args)?;"#,
            r"fn preflight_git_ignores_repo_fsmonitor_hook() {",
            r#"assert_eq!(command(&["--repo-root".to_string(), repo_s.to_string()]), Ok(0)); assert!(!marker.exists(), "preflight must not run repo-local fsmonitor");"#,
        ],
    );
}
#[rustfmt::skip]
fn assert_handoff_seal_source(root: &Path) {
    let rel = "crates/spawn-cli/src/deliver/seal.rs";
    let seal = read_normalized(root, rel);
    assert_contains_all(
        &seal,
        rel,
        &[
            r"fn read_regular_file_capped(path: &std::path::Path, cap: usize, what: &str) -> std::io::Result<Vec<u8>> { let flags = rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC;",
            r"if !file.metadata()?.file_type().is_file() { return Err(bad()); }",
            r#"let bytes = match read_regular_file_capped(path, RECORD_CAP, "a handoff") { Ok(bytes) => bytes, Err(error) if error.kind() == std::io::ErrorKind::NotFound => { return invalid(format!("there is no `{shown}`")); } Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => { return invalid(format!("`{shown}` is not a regular file")); }"#,
            r"fn preflight_file_rejects_symlink_and_non_regular() {",
            r#"std::os::unix::fs::symlink(&golden, &link).unwrap(); assert!(matches!(preflight_file(&link, None), Ok(HandoffPreflight::Invalid { violations }) if violations[0].contains("not a regular file")));"#,
        ],
    );
}
// ===========================================================================
// Witness contract oracles
// ===========================================================================
#[rustfmt::skip]
#[test]
fn boundary_matcher_slash_normalization_source_contract() {
    let root = repo_root();
    assert_boundary_matcher_source(&root);
    assert_boundary_matcher_behavior();
}
#[rustfmt::skip]
#[test]
fn discovered_terminal_metadata_redaction_source_contract() {
    let root = repo_root();
    assert_redact_metadata_core(&root);
    assert_cli_ls_redaction(&root);
    assert_redacted_terminal_behavior();
}
#[rustfmt::skip]
#[test]
fn discovered_terminal_metadata_discovery_source_contract() {
    let root = repo_root();
    assert_discovery_redaction(&root);
    assert_redacted_terminal_behavior();
}
#[rustfmt::skip]
#[test]
fn pool_home_preflight_fsmonitor_source_contract() {
    let root = repo_root();
    assert_ipc_pool_source(&root);
    assert_home_store_reuse_source(&root);
    assert_preflight_git_hardening_source(&root);
    assert_handoff_seal_source(&root);
}
#[rustfmt::skip]
#[test]
fn boundary_matcher_slash_normalization_refusal_contract() {
    let root = repo_root();
    assert_boundary_matcher_source(&root);
    assert_boundary_matcher_behavior();
    let rel = "crates/spawn-core/src/feature_coverage.rs";
    let coverage = read_normalized(&root, rel);
    assert_absent_all(
        &coverage,
        rel,
        &[
            r"pub fn match_exclusion(&self, path: &str) -> Option<&'a ExclusionRule> { let trimmed = path.trim_end_matches('/');",
            r"pub fn match_exclusion<'a>(policy: &'a BoundaryPolicy, path: &str) -> Option<&'a ExclusionRule> { let trimmed = path.trim_end_matches('/'); policy .exclusions .iter() .find(|rule| valid_boundary_pattern(&rule.pattern) && glob_matches(&rule.pattern, trimmed))",
            r"pub(crate) fn glob_matches(pattern: &str, path: &str) -> bool { let trimmed = pattern.trim_end_matches('/');",
            r"let candidate_parts = Segments::from_split(path.trim_end_matches('/'));",
            r"if pi < p.len() && (p[pi] == *qmark || p[pi] == t[ti]) { pi += 1; ti += 1; } else if pi < p.len() && p[pi] == *star {",
        ],
    );
}
#[rustfmt::skip]
#[test]
fn discovered_terminal_metadata_redaction_refusal_contract() {
    let root = repo_root();
    assert_redact_metadata_core(&root);
    assert_cli_ls_redaction(&root);
    assert_discovery_redaction(&root);
    assert_redacted_terminal_behavior();
    let rel = "crates/spawn-cli/src/agent_cmd.rs";
    let cli = read_normalized(&root, rel);
    assert_absent_all(
        &cli,
        rel,
        &[
            r"terminal.title = spawn_core::tui::sanitize_title(&terminal.title); terminal.agent = terminal .agent .as_deref() .map(spawn_core::tui::sanitize_title) .filter(|s| !s.is_empty());",
            r"terminal.screen_preview = terminal .screen_preview .as_deref() .and_then(spawn_core::tui::sanitize_screen_preview);",
        ],
    );
    let rel = "crates/spawn-host/src/herdr_global.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[r#"keep: item["keep"].as_bool().unwrap_or(false), }))"#],
    );
    let rel = "crates/spawn-node-proto/src/terminal_bridge.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[r"telemetry: self.telemetry.clone(), turn: self.turn, keep: self.keep, } } }"],
    );
}
#[rustfmt::skip]
#[test]
fn pool_home_preflight_fsmonitor_refusal_contract() {
    let root = repo_root();
    assert_ipc_pool_source(&root);
    assert_home_store_reuse_source(&root);
    assert_preflight_git_hardening_source(&root);
    assert_handoff_seal_source(&root);
    let rel = "crates/spawn-cli/src/serve/ipc/mod.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[
            r"conn.as_ref().is_some_and(|s| s.backend_pid().is_err());",
            r"struct PoolState { idle: Vec<PostgresStore>, in_use: usize, }",
            r"pub(crate) fn checkout_verified(self: &Arc<Self>) -> Result<CheckedOutConn, PoolError> { for _ in 0..=self.max { let conn = self.checkout()?; if !conn.was_reused() || conn.backend_pid().is_ok() { return Ok(conn); }",
            r"let conn = pool.checkout().map_err(PoolError::status_and_message)?;",
        ],
    );
    let rel = "crates/spawn-cli/src/serve/home.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[
            r#"drop(store); Ok(CoreReads { agents, remote_agents, follow_ups, restarts_24h, now_ms, home_facts, triage, nodes: super::nodes().map(|mut answer| answer["nodes"].take()), alerts: super::alerts("active=1"), })"#,
            r#"nodes: super::nodes().map(|mut answer| answer["nodes"].take()),"#,
        ],
    );
    let rel = "crates/spawn-cli/src/coord_cli/preflight.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[r#"let output = std::process::Command::new("git") .arg("-C") .arg(root) .args(args) .output() .map_err(|e| format!("git {rendered}: {e}"))?;"#],
    );
    let rel = "crates/spawn-cli/src/deliver/seal.rs";
    assert_absent_all(
        &read_normalized(&root, rel),
        rel,
        &[
            r"let meta = match std::fs::symlink_metadata(path) { Ok(m) => m,",
            r"let mut bytes = Vec::new(); std::fs::File::open(path)",
        ],
    );
}
#[rustfmt::skip]
#[test]
fn phase13_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_boundary_matcher_source(&root);
    assert_boundary_matcher_behavior();
    assert_redact_metadata_core(&root);
    assert_cli_ls_redaction(&root);
    assert_discovery_redaction(&root);
    assert_redacted_terminal_behavior();
    assert_ipc_pool_source(&root);
    assert_home_store_reuse_source(&root);
    assert_preflight_git_hardening_source(&root);
    assert_handoff_seal_source(&root);
}
