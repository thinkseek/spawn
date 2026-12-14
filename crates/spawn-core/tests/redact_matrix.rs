//! Wave S3-1 consolidated black-box contract matrix for secret redaction.
//!
//! The retired white-box permutation suites pinned dozens of overlapping
//! cases; here one table pins every secret *shape* and its exact rendering,
//! plus the cross-cutting invariants (idempotence, no-secret passthrough,
//! event-field coverage). The production rules are documented at the top of
//! `src/redact.rs`.

use spawn_core::event::EventKind;
use spawn_core::redact::{REDACTED, redact, redact_event};

/// Every row is `(label, input, expected)`. Labels name the contract so a
/// failure points at the exact shape that regressed.
const TABLE: &[(&str, &str, &str)] = &[
    // --- prefixed API keys -------------------------------------------------
    (
        "anthropic-sk-ant",
        "auth failed for sk-ant-api03-AbCdEf0123456789xyz, retry",
        "auth failed for [redacted], retry",
    ),
    (
        "github-ghp",
        "token ghp_0123456789abcdefABCDEF0123 rejected",
        "token [redacted] rejected",
    ),
    (
        "github-pat",
        "github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
        "[redacted]",
    ),
    (
        "aws-akia",
        "key AKIAIOSFODNN7EXAMPLE used",
        "key [redacted] used",
    ),
    (
        "openai-sk-proj",
        "k sk-proj-AbCdEf1234567890Zz used",
        "k [redacted] used",
    ),
    // look-alikes that are ordinary words must survive
    (
        "false-sk-learn",
        "pip install sk-learn",
        "pip install sk-learn",
    ),
    ("false-risk-dots", "risk-...done", "risk-...done"),
    ("false-elided-short", "sk-... and more", "sk-... and more"),
    ("false-sk-learn-dots", "sk-learn...done", "sk-learn...done"),
    (
        "false-ellipsis-word",
        "use sk-learn…done here",
        "use sk-learn…done here",
    ),
    (
        "false-risk-assessment",
        "risk-assessment",
        "risk-assessment",
    ),
    ("false-akia-short", "AKIAX is short", "AKIAX is short"),
    // --- elided keys as the dialog prints them ----------------------------
    (
        "elided-ant-colon",
        "ANTHROPIC_API_KEY: sk-ant-...Zq9xW3vT0aBcDeFgHiJk",
        "ANTHROPIC_API_KEY: [redacted]",
    ),
    (
        "elided-unicode",
        "key sk-ant-…Zq9x used",
        "key [redacted] used",
    ),
    ("elided-bare", "sk-...Zq9xW3", "[redacted]"),
    (
        "elided-proj",
        "key sk-proj-...Zq9xW3 used",
        "key [redacted] used",
    ),
    (
        "elided-tail-slash",
        "ANTHROPIC_API_KEY: sk-ant-...abcd/efgh+ijkl= set",
        "ANTHROPIC_API_KEY: [redacted] set",
    ),
    (
        "elided-tail-quote",
        "key='sk-...ab.cd/ef', next",
        "key='[redacted]', next",
    ),
    ("elided-tail-paren", "(sk-...abcd=)", "([redacted])"),
    ("elided-tail-border", "│sk-ant-...ab+cd│", "│[redacted]│"),
    ("elided-too-short-kept", "sk-...a.b", "sk-...a.b"),
    // --- bearer + credential headers --------------------------------------
    (
        "bearer-curl",
        "curl -H 'Authorization: Bearer eyJhbGciOi.J9x-y_z' https://api",
        "curl -H 'Authorization: Bearer [redacted]' https://api",
    ),
    (
        "header-x-api-key",
        "x-api-key: abcdef0123456789",
        "x-api-key: [redacted]",
    ),
    (
        "json-x-api-key",
        r#"{"X-Api-Key": "abc123def"}"#,
        r#"{"X-Api-Key": "[redacted]"}"#,
    ),
    (
        "auth-basic-scheme-kept",
        "Authorization: Basic dXNlcjpwYXNz",
        "Authorization: Basic [redacted]",
    ),
    (
        "auth-raw-value",
        "Authorization: abc123token",
        "Authorization: [redacted]",
    ),
    (
        "proxy-auth",
        "Proxy-Authorization: Bearer zzq",
        "Proxy-Authorization: Bearer [redacted]",
    ),
    (
        "cookie-header",
        "Cookie: session=abc123; theme=dark",
        "Cookie: [redacted]; theme=dark",
    ),
    (
        "header-suffix-token",
        "X-Auth-Token: tok_123",
        "X-Auth-Token: [redacted]",
    ),
    (
        "header-suffix-key",
        "PRIVATE-KEY: abcdef",
        "PRIVATE-KEY: [redacted]",
    ),
    (
        "header-suffix-secret",
        "x-client-secret: shh",
        "x-client-secret: [redacted]",
    ),
    (
        "header-suffix-password",
        "X-Admin-Password: hunter2",
        "X-Admin-Password: [redacted]",
    ),
    // a non-authorization header whose first token is a scheme word still
    // collapses both tokens so the second cannot survive.
    (
        "letteronly-header-two-tokens",
        "X-Api-Key: lettersonly more",
        "X-Api-Key: [redacted]",
    ),
    // --- URL userinfo ------------------------------------------------------
    (
        "url-password",
        "postgres://user:secret@db:5432/app",
        "postgres://user:[redacted]@db:5432/app",
    ),
    (
        "url-no-password",
        "https://example.com/path",
        "https://example.com/path",
    ),
    (
        "url-password-at-slash",
        "https://u:p@ss/w0rd@host/x",
        "https://u:[redacted]@host/x",
    ),
    (
        "url-comma-bounded",
        "pg://a:b@h1/x, pg://c:d@h2/y",
        "pg://a:[redacted]@h1/x, pg://c:[redacted]@h2/y",
    ),
    // --- assignments -------------------------------------------------------
    (
        "assign-token",
        "export API_TOKEN=abc123def456",
        "export API_TOKEN=[redacted]",
    ),
    (
        "assign-secret",
        "CLIENT_SECRET=shhvalue",
        "CLIENT_SECRET=[redacted]",
    ),
    ("assign-key", "api_key=sk-live-9999", "api_key=[redacted]"),
    ("assign-auth", "AUTH=tok_abc123", "AUTH=[redacted]"),
    (
        "assign-credentials",
        "CREDENTIALS=u:p",
        "CREDENTIALS=[redacted]",
    ),
    ("assign-cookie", "COOKIE=sid=1", "COOKIE=[redacted]"),
    (
        "assign-password-upper",
        "PASSWORD=hunter2",
        "PASSWORD=[redacted]",
    ),
    ("assign-pass", "DB_PASS=pw", "DB_PASS=[redacted]"),
    ("assign-pwd", "PGPASSWORD=postgres", "PGPASSWORD=[redacted]"),
    (
        "assign-lower",
        "db_password=secret",
        "db_password=[redacted]",
    ),
    (
        "query-token",
        "https://h/x?token=abc&y=1",
        "https://h/x?token=[redacted]&y=1",
    ),
    // --- JSON keys ---------------------------------------------------------
    (
        "json-password",
        r#"{"password": "hunter2", "ok": true}"#,
        r#"{"password": "[redacted]", "ok": true}"#,
    ),
    (
        "json-token-nested",
        r#"{"a":{"token":"t"}}"#,
        r#"{"a":{"token":"[redacted]"}}"#,
    ),
    // --- credential flags --------------------------------------------------
    (
        "flag-password-eq",
        "--password hunter2",
        "--password [redacted]",
    ),
    (
        "flag-password-space",
        "--password=hunter2",
        "--password=[redacted]",
    ),
    (
        "flag-user-colon",
        "-u alice:secret cmd",
        "-u alice:[redacted] cmd",
    ),
    (
        "sshpass-p",
        "sshpass -p s3cr3t ssh host",
        "sshpass -p [redacted] ssh host",
    ),
    (
        "mysql-pv",
        "mysql -uroot -psecret db",
        "mysql -uroot -p[redacted] db",
    ),
    // --- PEM private keys: the whole marker-to-marker block collapses ---
    (
        "pem-rsa",
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\nabcdef\n-----END RSA PRIVATE KEY-----",
        "[redacted]",
    ),
    (
        "pem-openssh",
        "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\n-----END OPENSSH PRIVATE KEY-----",
        "[redacted]",
    ),
    (
        "pem-ec",
        "-----BEGIN EC PRIVATE KEY-----\nMHcCAQEE\n-----END EC PRIVATE KEY-----",
        "[redacted]",
    ),
    (
        "pem-pkcs8",
        "-----BEGIN PRIVATE KEY-----\nMIIBVQIBADAN\n-----END PRIVATE KEY-----",
        "[redacted]",
    ),
    // --- plain prose -------------------------------------------------------
    (
        "plain-unchanged",
        "the build finished with 0 errors",
        "the build finished with 0 errors",
    ),
    ("empty", "", ""),
];

#[test]
fn every_table_row_redacts_to_its_pinned_rendering() {
    let mut mismatches = Vec::new();
    for (label, input, expected) in TABLE {
        let actual = redact(input);
        if &actual != expected {
            mismatches.push(format!(
                "row `{label}`\n  in:  {input:?}\n  got: {actual:?}\n  exp: {expected:?}"
            ));
        }
    }
    assert!(mismatches.is_empty(), "\n{}", mismatches.join("\n"));
}

#[test]
fn redaction_is_idempotent_fixed_point() {
    for (label, input, _) in TABLE {
        let once = redact(input);
        let twice = redact(&once);
        assert_eq!(once, twice, "row `{label}` not a fixed point");
        // A second pass must never reveal a surviving secret marker shape.
        assert!(
            !once.contains("sk-ant-api"),
            "row `{label}` leaked a key prefix"
        );
    }
}

#[test]
fn no_secret_text_is_returned_byte_identical() {
    for plain in [
        "nothing sensitive here",
        "exit code 0",
        "the quick brown fox",
        "a normal url https://example.com/a?b=c",
    ] {
        assert_eq!(redact(plain), plain);
    }
}

#[test]
fn long_key_like_rows_are_classified_by_shape_not_hex_length() {
    let sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    let sha_upper = sha256.to_uppercase();
    // (row, must_be_redacted)
    let cases: Vec<(String, bool)> = vec![
        ("1f9e0c2b7a4d5e6f8091a2b3c4d5e6f708192a3b".to_string(), false), // git SHA
        (sha256.to_string(), false),                                    // hex SHA-256
        (sha_upper, false),
        ("n4bQgYhMfWWaL+qgxVrQFaO/TxsrC4Is0V1sFbDwCgg=".to_string(), false), // base64 SHA-256
        ("Ab+/".repeat(14), false), // 56 chars: under the 60-char floor
        ("Ab+/".repeat(15), true),  // 60 chars
        ("7iaw3Ur350mqGo7jwQrpkj9hiYB3Lkc/iBml1JQODbJ6wYX4oOHV+E+IvIh/1nsUNzLDBMxfqa2Ob1f1ACio/w==".to_string(), true),
        ("handleTerminalScreenDeltaRedactionForSplitPrivateKeyBodyRows".to_string(), true),
        ("12 apples".to_string(), false),
    ];
    for (row, goes) in cases {
        let out = redact(&row);
        assert_eq!(
            out.contains(REDACTED),
            goes,
            "row `{row}` (goes={goes}) -> {out:?}"
        );
        if goes {
            assert!(!out.contains(&row));
        }
    }
}

#[test]
fn elided_key_in_a_bordered_line_keeps_border_and_hides_tail() {
    let line = "│ ANTHROPIC_API_KEY: sk-ant-...Zq9xW3vT0aBcDeFgHiJk │";
    let out = redact(line);
    assert_eq!(out, "│ ANTHROPIC_API_KEY: [redacted] │");
    assert!(!out.contains("Zq9x"));
}

#[test]
fn redact_event_masks_credentials_in_free_text_fields() {
    let mut kind = EventKind::TurnFailed {
        error: "curl failed with Authorization: Bearer eyJsecret token".to_string(),
        status: None,
        error_kind: None,
    };
    redact_event(&mut kind);
    let rendered = format!("{kind:?}");
    assert!(rendered.contains(REDACTED));
    assert!(!rendered.contains("eyJsecret"));

    // A non-free-text identifier is left alone.
    let mut finished = EventKind::CommandFinished {
        command_id: spawn_core::id::CommandId(7),
        succeeded: false,
        error: Some("PGPASSWORD=hunter2 refused".to_string()),
    };
    redact_event(&mut finished);
    assert!(format!("{finished:?}").contains(REDACTED));
    assert_eq!(
        finished_command_id(&finished),
        Some(spawn_core::id::CommandId(7))
    );
}

fn finished_command_id(kind: &EventKind) -> Option<spawn_core::id::CommandId> {
    match kind {
        EventKind::CommandFinished { command_id, .. } => Some(*command_id),
        _ => None,
    }
}
