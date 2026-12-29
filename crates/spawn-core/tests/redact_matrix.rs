//! Black-box contract matrix for secret redaction.

use spawn_core::event::EventKind;
use spawn_core::id::CommandId;
use spawn_core::redact::{REDACTED, redact, redact_event};

const TABLE: &[(&str, &str)] = &[
    (
        "auth failed for sk-ant-api03-AbCdEf0123456789xyz, retry",
        "auth failed for [redacted], retry",
    ),
    (
        "token ghp_0123456789abcdefABCDEF0123 rejected",
        "token [redacted] rejected",
    ),
    (
        "github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
        "[redacted]",
    ),
    ("key AKIAIOSFODNN7EXAMPLE used", "key [redacted] used"),
    ("k sk-proj-AbCdEf1234567890Zz used", "k [redacted] used"),
    ("pip install sk-learn", "pip install sk-learn"),
    ("risk-...done", "risk-...done"),
    ("sk-... and more", "sk-... and more"),
    ("sk-learn...done", "sk-learn...done"),
    ("use sk-learn…done here", "use sk-learn…done here"),
    ("risk-assessment", "risk-assessment"),
    ("AKIAX is short", "AKIAX is short"),
    (
        "ANTHROPIC_API_KEY: sk-ant-...Zq9xW3vT0aBcDeFgHiJk",
        "ANTHROPIC_API_KEY: [redacted]",
    ),
    ("key sk-ant-…Zq9x used", "key [redacted] used"),
    ("sk-...Zq9xW3", "[redacted]"),
    ("key sk-proj-...Zq9xW3 used", "key [redacted] used"),
    (
        "ANTHROPIC_API_KEY: sk-ant-...abcd/efgh+ijkl= set",
        "ANTHROPIC_API_KEY: [redacted] set",
    ),
    ("key='sk-...ab.cd/ef', next", "key='[redacted]', next"),
    ("(sk-...abcd=)", "([redacted])"),
    ("│sk-ant-...ab+cd│", "│[redacted]│"),
    ("sk-...a.b", "sk-...a.b"),
    (
        "curl -H 'Authorization: Bearer eyJhbGciOi.J9x-y_z' https://api",
        "curl -H 'Authorization: Bearer [redacted]' https://api",
    ),
    ("x-api-key: abcdef0123456789", "x-api-key: [redacted]"),
    (
        r#"{"X-Api-Key": "abc123def"}"#,
        r#"{"X-Api-Key": "[redacted]"}"#,
    ),
    (
        "Authorization: Basic dXNlcjpwYXNz",
        "Authorization: Basic [redacted]",
    ),
    ("Authorization: abc123token", "Authorization: [redacted]"),
    (
        "Proxy-Authorization: Bearer zzq",
        "Proxy-Authorization: Bearer [redacted]",
    ),
    ("Cookie: session=abc123; theme=dark", "Cookie: [redacted]"),
    ("X-Auth-Token: tok_123", "X-Auth-Token: [redacted]"),
    ("PRIVATE-KEY: abcdef", "PRIVATE-KEY: [redacted]"),
    ("x-client-secret: shh", "x-client-secret: [redacted]"),
    ("X-Admin-Password: hunter2", "X-Admin-Password: [redacted]"),
    ("X-Api-Key: lettersonly more", "X-Api-Key: [redacted]"),
    (
        "postgres://user:secret@db:5432/app",
        "postgres://user:[redacted]@db:5432/app",
    ),
    ("https://example.com/path", "https://example.com/path"),
    ("https://u:p@ss/w0rd@host/x", "https://u:[redacted]@host/x"),
    (
        "pg://a:b@h1/x, pg://c:d@h2/y",
        "pg://a:[redacted]@h1/x, pg://c:[redacted]@h2/y",
    ),
    (
        "export API_TOKEN=abc123def456",
        "export API_TOKEN=[redacted]",
    ),
    ("CLIENT_SECRET=shhvalue", "CLIENT_SECRET=[redacted]"),
    ("api_key=sk-live-9999", "api_key=[redacted]"),
    ("AUTH=tok_abc123", "AUTH=[redacted]"),
    ("CREDENTIALS=u:p", "CREDENTIALS=[redacted]"),
    ("COOKIE=sid=1", "COOKIE=[redacted]"),
    ("PASSWORD=hunter2", "PASSWORD=[redacted]"),
    ("DB_PASS=pw", "DB_PASS=[redacted]"),
    ("PGPASSWORD=postgres", "PGPASSWORD=[redacted]"),
    ("db_password=secret", "db_password=[redacted]"),
    (
        "https://h/x?token=abc&y=1",
        "https://h/x?token=[redacted]&y=1",
    ),
    (
        r#"{"password": "hunter2", "ok": true}"#,
        r#"{"password": "[redacted]", "ok": true}"#,
    ),
    (r#"{"a":{"token":"t"}}"#, r#"{"a":{"token":"[redacted]"}}"#),
    ("--password hunter2", "--password [redacted]"),
    ("--password=hunter2", "--password=[redacted]"),
    ("-u alice:secret cmd", "-u alice:[redacted] cmd"),
    (
        "sshpass -p s3cr3t ssh host",
        "sshpass -p [redacted] ssh host",
    ),
    ("mysql -uroot -psecret db", "mysql -uroot -p[redacted] db"),
    (
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\nabcdef\n-----END RSA PRIVATE KEY-----",
        "[redacted]",
    ),
    (
        "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\n-----END OPENSSH PRIVATE KEY-----",
        "[redacted]",
    ),
    (
        "-----BEGIN EC PRIVATE KEY-----\nMHcCAQEE\n-----END EC PRIVATE KEY-----",
        "[redacted]",
    ),
    (
        "-----BEGIN PRIVATE KEY-----\nMIIBVQIBADAN\n-----END PRIVATE KEY-----",
        "[redacted]",
    ),
    (
        "the build finished with 0 errors",
        "the build finished with 0 errors",
    ),
    (
        "https://user:123456@host/db",
        "https://user:[redacted]@host/db",
    ),
    (
        "https://host:8080/path/user@example.com",
        "https://host:8080/path/user@example.com",
    ),
    (
        "Authorization: OAuth2 tok_secret123",
        "Authorization: OAuth2 [redacted]",
    ),
    (
        "Authorization: AWS4-HMAC-SHA256 Credential=AKIA1234567890ABCD/20261228",
        "Authorization: AWS4-HMAC-SHA256 [redacted]",
    ),
    (
        "Authorization: abc123 request_id=42",
        "Authorization: [redacted] request_id=42",
    ),
    (
        r#"--password "my secret pass" cmd"#,
        r#"--password "[redacted]" cmd"#,
    ),
    (
        r#"--password "a\"b c" cmd"#,
        r#"--password "[redacted]" cmd"#,
    ),
    (
        r#"--password "first"second cmd"#,
        "--password [redacted] cmd",
    ),
    (
        r#"-u "alice:p@ss word" cmd"#,
        r#"-u "alice:[redacted]" cmd"#,
    ),
    (r#"-u "alice:one"two cmd"#, "-u [redacted] cmd"),
    ("--password == next", "--password [redacted] next"),
    ("mysql -uroot -pabc=def db", "mysql -uroot -p[redacted] db"),
    ("mysql -uroot -p=secret db", "mysql -uroot -p[redacted] db"),
    (
        r#"mysql -uroot -pfirst"second" db"#,
        "mysql -uroot -p[redacted] db",
    ),
    (
        r#"mysql -uroot -p"my secret" db"#,
        r#"mysql -uroot -p"[redacted]" db"#,
    ),
    (r#"PASSWORD="a\"b" next"#, r#"PASSWORD="[redacted]" next"#),
    (
        r#"{"cmd": "app --password hunter2", "ok": true}"#,
        r#"{"cmd": "app --password [redacted]", "ok": true}"#,
    ),
    (
        r#"{"cmd": "curl -u alice:secret", "ok": true}"#,
        r#"{"cmd": "curl -u alice:[redacted]", "ok": true}"#,
    ),
    (
        r#"CommandFinished { error: Some("app --password hunter2"), succeeded: false }"#,
        r#"CommandFinished { error: Some("app --password [redacted]"), succeeded: false }"#,
    ),
    (
        "error running 'app --password hunter2', retrying",
        "error running 'app --password [redacted]', retrying",
    ),
    (
        "error running 'mysql -uroot -psecret', retrying",
        "error running 'mysql -uroot -p[redacted]', retrying",
    ),
    (
        "postgres://user:secret@cookie:5432",
        "postgres://user:[redacted]@cookie:5432",
    ),
    (
        "https://u:p@x-api-key:8443",
        "https://u:[redacted]@x-api-key:8443",
    ),
    (
        r#"curl -H "User-Agent: Alice's Bot" -u 'alice:secret' https://api"#,
        r#"curl -H "User-Agent: Alice's Bot" -u 'alice:[redacted]' https://api"#,
    ),
    (
        "don't run app --password 'hunter2'",
        "don't run app --password '[redacted]'",
    ),
    (
        "can't connect: mysql -uroot -p'secret' db",
        "can't connect: mysql -uroot -p'[redacted]' db",
    ),
    (
        r#"{"msg": "user's login failed", "cmd": "app --password 'hunter2'"}"#,
        r#"{"msg": "user's login failed", "cmd": "app --password '[redacted]'"}"#,
    ),
    (
        "it's failing: sshpass -p 's3cr3t' ssh host",
        "it's failing: sshpass -p '[redacted]' ssh host",
    ),
    (
        r#"echo '5" display' && app --password "hunter2""#,
        r#"echo '5" display' && app --password "[redacted]""#,
    ),
    (
        "error running 'can't run app --password hunter2', next 'retry'",
        "error running 'can't run app --password [redacted]', next 'retry'",
    ),
    (
        "users' login: app --password 'hunter2'",
        "users' login: app --password '[redacted]'",
    ),
    (
        r#"{"cmd": "app --password ", "ok": true}"#,
        r#"{"cmd": "app --password ", "ok": true}"#,
    ),
    ("", ""),
];

#[test]
fn redaction_table_idempotence_shapes_and_events() {
    let mismatches: Vec<String> = TABLE
        .iter()
        .filter_map(|(input, expected)| {
            let actual = redact(input);
            (&actual != expected)
                .then(|| format!("in: {input:?}\n  got: {actual:?}\n  exp: {expected:?}"))
        })
        .collect();
    assert!(mismatches.is_empty(), "\n{}", mismatches.join("\n"));

    for (input, _) in TABLE {
        let once = redact(input);
        assert_eq!(once, redact(&once), "not a fixed point: {input:?}");
        assert!(!once.contains("sk-ant-api"), "leaked key prefix: {input:?}");
    }
    for plain in [
        "nothing sensitive here",
        "exit code 0",
        "the quick brown fox",
        "a normal url https://example.com/a?b=c",
    ] {
        assert_eq!(redact(plain), plain);
    }

    let sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    for (row, goes) in [
        ("1f9e0c2b7a4d5e6f8091a2b3c4d5e6f708192a3b".to_string(), false),
        (sha256.to_string(), false),
        (sha256.to_uppercase(), false),
        ("n4bQgYhMfWWaL+qgxVrQFaO/TxsrC4Is0V1sFbDwCgg=".to_string(), false),
        ("Ab+/".repeat(14), false),
        ("Ab+/".repeat(15), true),
        ("7iaw3Ur350mqGo7jwQrpkj9hiYB3Lkc/iBml1JQODbJ6wYX4oOHV+E+IvIh/1nsUNzLDBMxfqa2Ob1f1ACio/w==".to_string(), true),
        ("handleTerminalScreenDeltaRedactionForSplitPrivateKeyBodyRows".to_string(), true),
        ("12 apples".to_string(), false),
    ] {
        let out = redact(&row);
        assert_eq!(out.contains(REDACTED), goes, "row `{row}` -> {out:?}");
        if goes {
            assert!(!out.contains(&row));
        }
    }

    let bordered = redact("│ ANTHROPIC_API_KEY: sk-ant-...Zq9xW3vT0aBcDeFgHiJk │");
    assert_eq!(bordered, "│ ANTHROPIC_API_KEY: [redacted] │");
    assert!(!bordered.contains("Zq9x"));

    let mut kind = EventKind::TurnFailed {
        error: "curl failed with Authorization: Bearer eyJsecret token".to_string(),
        status: None,
        error_kind: None,
    };
    redact_event(&mut kind);
    let rendered = format!("{kind:?}");
    assert!(rendered.contains(REDACTED) && !rendered.contains("eyJsecret"));

    let mut finished = EventKind::CommandFinished {
        command_id: CommandId(7),
        succeeded: false,
        error: Some("PGPASSWORD=hunter2 refused".to_string()),
    };
    redact_event(&mut finished);
    assert!(format!("{finished:?}").contains(REDACTED));
    assert!(matches!(
        finished,
        EventKind::CommandFinished {
            command_id: CommandId(7),
            ..
        }
    ));
}

#[test]
fn redact_strings_redacts_json_keys_and_keeps_collisions() {
    use spawn_core::redact::redact_strings;
    let mut payload = serde_json::json!({"sk-ant-0123456789abcdef": "v"});
    redact_strings(&mut payload);
    assert_eq!(
        payload
            .get("[redacted]")
            .and_then(serde_json::Value::as_str),
        Some("v")
    );
    assert!(!payload.to_string().contains("sk-ant-"));

    let mut collided = serde_json::json!({
        "sk-ant-0123456789abcdef": 1,
        "sk-ant-fedcba9876543210": 2,
        "keep": {"sk-ant-0123456789abcdef": "x"}
    });
    redact_strings(&mut collided);
    assert_eq!(collided.as_object().unwrap().len(), 3, "{collided}");
    assert_eq!(collided["keep"]["[redacted]"], "x");
    let redacted_keys = collided
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| k.starts_with("[redacted]"))
        .count();
    assert_eq!(redacted_keys, 2, "{collided}");
}

fn sample_dirty_terminal() -> spawn_core::tui::DiscoveredTerminal {
    use spawn_core::agent_events::{
        DiscoveryConfidence, SessionAttachment, SessionDiscoveryMethod, SessionDiscoveryStatus,
        SessionFileFormat, TerminalTelemetrySummary,
    };
    use spawn_core::port::AgentStatus;
    use spawn_core::tui::{DiscoveredTerminal, ExitCause, TerminalLiveState, TerminalOrigin};
    use std::collections::BTreeMap;

    DiscoveredTerminal {
        structured_driver: true,
        driver_kind: Some("t3\x1b[31m_code\x07".into()),
        address: "https://alice:s3cr3t@node1/t1\x1b[32m\x00".into(),
        machine: Some("https://bob:hunter2@n252\u{202e}\x07".into()),
        name: Some("main\x1b[0m".into()),
        origin: TerminalOrigin::SpawnManaged {
            owner_session: "spawn\x07".into(),
            terminal_name: "term-\x1b[31m1".into(),
            workspace: Some("/ws/Authorization: Bearer tok_secret\x07".into()),
        },
        state: TerminalLiveState::Exited {
            cause: ExitCause::Lost {
                reason: Some("killed\x1b[31m PGPASSWORD=hunter2\r\n".into()),
            },
        },
        cwd: "/tmp/\x1b]0;pwn\x07work\x00/repo".into(),
        title: "title".into(),
        argv: vec![
            "curl\x07".into(),
            "-H".into(),
            "Authorization: Bearer \x1b[31meyJsecret123\x07".into(),
            "x".repeat(5000),
        ],
        labels: BTreeMap::from([("k\x07".into(), "v\x1b[31m PGPASSWORD=pw\x00".into())]),
        cols: 80,
        rows: 24,
        agent: Some("claude".into()),
        agent_status: AgentStatus::Idle,
        agent_phase: None,
        current_activity: None,
        screen_preview: None,
        session: Some(SessionAttachment {
            path: "/home/u/\x1b[31mseg.jsonl\x07".into(),
            format: SessionFileFormat::ClaudeJsonl,
            method: SessionDiscoveryMethod::ProcessOpenFd,
            confidence: DiscoveryConfidence::ExactFd,
            native_session_id: Some("sid\x07-1".into()),
            cwd: Some("/tmp/s\x07cwd".into()),
        }),
        telemetry: Some(TerminalTelemetrySummary {
            process_count: 1,
            child_count: 0,
            total_rss_kib: 100,
            active_command: Some("cmd\x1b[31m --password hunter2\x07".into()),
            discovery_status: SessionDiscoveryStatus::ReadFailed {
                reason: "err\x07 PGPASSWORD=pw".into(),
            },
            session_bytes: None,
            session_mtime_ms: None,
        }),
        turn: 1,
        keep: false,
    }
}

#[test]
fn discovered_terminal_redact_metadata_sanitizes_all_fields_and_preserves_valid_values() {
    use spawn_core::agent_events::SessionDiscoveryStatus;
    use spawn_core::tui::{DiscoveredTerminal, ExitCause, TerminalLiveState, TerminalOrigin};
    use std::collections::BTreeMap;

    let mut term = sample_dirty_terminal();
    term.redact_metadata();

    assert_eq!(term.driver_kind.as_deref(), Some("t3_code"));
    assert_eq!(term.address, "https://alice:[redacted]@node1/t1");
    assert_eq!(term.machine.as_deref(), Some("https://bob:[redacted]@n252"));
    assert_eq!(term.cwd, "/tmp/work/repo");
    assert_eq!(term.argv[0], "curl");
    assert_eq!(term.argv[2], "Authorization: Bearer [redacted]");
    assert!(term.argv[3].chars().count() <= 4096);
    assert_eq!(
        term.labels.get("k").map(String::as_str),
        Some("v PGPASSWORD=[redacted]")
    );
    assert!(matches!(
        &term.origin,
        TerminalOrigin::SpawnManaged {
            owner_session,
            terminal_name,
            workspace: Some(ws),
        } if owner_session == "spawn"
            && terminal_name == "term-1"
            && ws == "/ws/Authorization: Bearer [redacted]"
    ));
    assert!(matches!(
        &term.state,
        TerminalLiveState::Exited {
            cause: ExitCause::Lost { reason: Some(r) }
        } if r == "killed PGPASSWORD=[redacted]"
    ));
    let sess = term.session.as_ref().unwrap();
    assert_eq!(sess.path, "/home/u/seg.jsonl");
    assert_eq!(sess.native_session_id.as_deref(), Some("sid-1"));
    assert_eq!(sess.cwd.as_deref(), Some("/tmp/scwd"));
    let tel = term.telemetry.as_ref().unwrap();
    assert_eq!(
        tel.active_command.as_deref(),
        Some("cmd --password [redacted]")
    );
    assert!(matches!(
        &tel.discovery_status,
        SessionDiscoveryStatus::ReadFailed { reason } if reason == "err PGPASSWORD=[redacted]"
    ));

    let mut valid = DiscoveredTerminal {
        address: "n252/t1".into(),
        machine: Some("n252".into()),
        cwd: "/data01/projects/spawn".into(),
        argv: vec!["claude".into(), "--resume".into(), "sess-42".into()],
        labels: BTreeMap::from([("spawn_owner".into(), "spawn".into())]),
        ..term
    };
    valid.redact_metadata();
    assert_eq!(valid.address, "n252/t1");
    assert_eq!(valid.machine.as_deref(), Some("n252"));
    assert_eq!(valid.cwd, "/data01/projects/spawn");
    assert_eq!(valid.argv, vec!["claude", "--resume", "sess-42"]);
    assert_eq!(
        valid.labels.get("spawn_owner").map(String::as_str),
        Some("spawn")
    );
}

#[test]
fn audit184_quoted_folded_cookie_and_flag_shapes() {
    let cases = [
        (
            "Authorization: Bearer \"abcdefgh1234\"",
            "Authorization: Bearer \"[redacted]\"",
        ),
        (
            "Authorization: Basic \"dXNlcjpwYXNz\"",
            "Authorization: Basic \"[redacted]\"",
        ),
        (
            "Authorization: Bearer \"abc\\\"defgh1234\"",
            "Authorization: Bearer \"[redacted]\"",
        ),
        (
            "X-Api-Key: \"abcdefgh\\\"moretoken\"",
            "X-Api-Key: \"[redacted]\"",
        ),
        (
            "Authorization: Bearer\n abcdefgh12345678",
            "Authorization: Bearer\n [redacted]",
        ),
        ("X-Api-Key: abcdefgh\n moretoken", "X-Api-Key: [redacted]"),
        (
            "Set-Cookie: sid=abc123; Path=/; HttpOnly",
            "Set-Cookie: [redacted]",
        ),
        (
            "Cookie: a=secret\n b=other\nNext: x",
            "Cookie: [redacted]\nNext: x",
        ),
        ("API_TOKEN = abc123", "API_TOKEN = [redacted]"),
        ("PASSWORD = \"hunter2\"", "PASSWORD = \"[redacted]\""),
        (
            "curl -uuser:pass https://x",
            "curl -uuser:[redacted] https://x",
        ),
        (
            "curl --proxy-user user:pass https://x",
            "curl --proxy-user user:[redacted] https://x",
        ),
        (
            "curl --oauth2-bearer tok123456 https://x",
            "curl --oauth2-bearer [redacted] https://x",
        ),
        ("sshpass -psecret ssh host", "sshpass -p[redacted] ssh host"),
        ("password: hunter2", "password: [redacted]"),
        ("token: abc123", "token: [redacted]"),
        ("secret: shh", "secret: [redacted]"),
        ("api_key: abc123", "api_key: [redacted]"),
        ("//user:pass@host/x", "//user:[redacted]@host/x"),
        (
            "https://user:pa://ss@host/path",
            "https://user:[redacted]@host/path",
        ),
    ];
    let mismatches: Vec<String> = cases
        .iter()
        .filter_map(|(input, expected)| {
            let actual = redact(input);
            (actual != *expected || redact(&actual) != actual)
                .then(|| format!("in: {input:?}\n  got: {actual:?}\n  exp: {expected:?}"))
        })
        .collect();
    assert!(mismatches.is_empty(), "\n{}", mismatches.join("\n"));
}
