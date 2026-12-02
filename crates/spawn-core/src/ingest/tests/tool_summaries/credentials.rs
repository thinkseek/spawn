#![cfg(test)]
//! The credentials a tool call carries never reach its summary.

use super::summary;
use crate::ingest::TOOL_SUMMARY_CHARS;
use serde_json::json;

/// A command's credentials never reach the summary: an assignment's
/// value, a bearer token, a URL's password, an API key.
#[test]
fn a_summary_loses_the_credentials_a_command_carries() {
    assert_eq!(
        summary(
            "Bash",
            &json!({"command": "PGPASSWORD=s3cret psql -h db -U spawn"})
        )
        .as_deref(),
        Some("psql …"),
        "the set-up goes and the words stop at the first flag"
    );
    let curl = summary(
        "Bash",
        &json!({"command": "curl -H \"Authorization: Bearer abcdef0123456789abcdef\" https://api.example/v1"}),
    )
    .unwrap_or_default();
    assert!(!curl.contains("abcdef0123456789abcdef"), "{curl}");
    let url = summary(
        "Bash",
        &json!({"command": "psql postgres://spawn:pa55w0rd@db:5432/spawn"}),
    )
    .unwrap_or_default();
    assert!(!url.contains("pa55w0rd"), "{url}");
    let key = summary(
        "Bash",
        &json!({"command": "export X=sk-0123456789abcdefghij; run"}),
    )
    .unwrap_or_default();
    assert!(!key.contains("sk-0123456789abcdefghij"), "{key}");
}

/// The redaction runs before the cut: a key that the cut would split
/// is gone whole, and a long summary is at most the limit.
#[test]
fn a_long_summary_is_cut_after_its_credentials_go() {
    let command = format!("{} sk-{}", "x".repeat(150), "a".repeat(30));
    let cut = summary("Bash", &json!({ "command": command })).unwrap_or_default();
    assert!(
        cut.chars().count() <= TOOL_SUMMARY_CHARS,
        "{}",
        cut.chars().count()
    );
    assert!(cut.ends_with('…'));
    assert!(!cut.contains("sk-aaaa"), "{cut}");
}

/// rev-e's probe (review-ui-ia-tools.md): every row's credential is
/// gone from the summary a Bash call stores.
#[test]
fn a_commands_credentials_of_every_probed_shape_go() {
    let secrets = [
        (
            "curl -u alice:hunter2pass https://api.example/v1",
            "hunter2pass",
        ),
        (
            "curl -H 'Authorization: Basic YWxpY2U6aHVudGVyMg==' https://x",
            "YWxpY2U6aHVudGVyMg",
        ),
        (
            "curl -H \"Authorization: s3cr3tR4wT0k3n\" https://x",
            "s3cr3tR4wT0k3n",
        ),
        (
            "curl -H 'Authorization: token 0123456789abcdef0123' https://x",
            "0123456789abcdef0123",
        ),
        (
            "curl -H 'PRIVATE-TOKEN: glpat-AbCdEf0123456789' https://x",
            "AbCdEf0123456789",
        ),
        (
            "curl -H 'X-Auth-Token: abcd1234efgh5678' https://x",
            "abcd1234efgh5678",
        ),
        ("mysql --password hunter2pass -u root", "hunter2pass"),
        ("mysql -phunter2pass -u root", "hunter2pass"),
        ("sshpass -p hunter2pass ssh host", "hunter2pass"),
        ("DB_PASS=hunter2pass ./run", "hunter2pass"),
        ("PGPWD=hunter2pass ./run", "hunter2pass"),
        ("X_TOKEN=abcdef123456 ./run", "abcdef123456"),
        (
            "DATABASE_URL=postgres://spawn:hunter2pass@db/spawn ./run",
            "hunter2pass",
        ),
        ("psql postgres://spawn:hun@ter2pass@db/spawn", "ter2pass"),
        ("psql postgres://spawn:hun/ter2pass@db/spawn", "ter2pass"),
        (
            "curl -d '{\"token\": \"abcdef123456\"}' https://x",
            "abcdef123456",
        ),
        ("cat > .env <<EOF\nTOKEN=abcdef123456\nEOF", "abcdef123456"),
        (
            "curl -H \"Authorization: Bearer \\\n  abcdef0123456789abcdef\" https://x",
            "abcdef0123456789abcdef",
        ),
    ];
    for (command, secret) in secrets {
        let stored = summary("Bash", &json!({ "command": command })).unwrap_or_default();
        assert!(!stored.contains(secret), "{command:?} stored {stored:?}");
        assert!(!stored.is_empty(), "{command:?}");
    }
}

/// Every probe of rev-e's two rounds (review-ui-ia-tools.md): the
/// secret is not in the summary, by construction.
#[test]
fn every_probed_secret_is_out_of_the_summary() {
    let bash = |command: &str| summary("Bash", &json!({ "command": command })).unwrap_or_default();
    let fetch = |url: &str| summary("WebFetch", &json!({ "url": url })).unwrap_or_default();
    for (stored, secret) in [
        (
            bash("curl -H 'Authorization:Basic YWxpY2U6aHVudGVyMg==' https://x"),
            "YWxpY2U6aHVudGVyMg",
        ),
        (
            bash("curl -H 'Authorization: abcdefSECRETxyz' -H 'Accept: a' https://x"),
            "SECRET",
        ),
        (bash("http GET x Authorization:abcdefSECRETxyz"), "SECRET"),
        (
            bash("curl -H 'Cookie: theme=dark; sessionid=abc123SECRET' https://x"),
            "SECRET",
        ),
        (bash("curl -b 'sessionid=abc123SECRET' https://x"), "SECRET"),
        (
            bash("curl -H 'apikey: eyJhbGciOiJIUzI1NiJ9SECRET' https://x"),
            "SECRET",
        ),
        (
            bash("docker login -u alice -p hunter2pass registry.example"),
            "hunter2pass",
        ),
        (bash("vault login --token hunter2pass"), "hunter2pass"),
        (bash("tool --api-key hunter2pass run"), "hunter2pass"),
        (bash("az login --client-secret hunter2pass"), "hunter2pass"),
        (bash("curl -ualice:hunter2pass https://x"), "hunter2pass"),
        (
            bash("curl --user=alice:hunter2pass https://x"),
            "hunter2pass",
        ),
        (
            bash("git clone https://abcdef0123SECRETtoken@github.com/o/r"),
            "SECRET",
        ),
        (
            bash("cd db && mysql -u root -phunter2pass app"),
            "hunter2pass",
        ),
        (bash("PGPASSWORD=hunter2pass psql"), "hunter2pass"),
        (
            fetch("https://abcdef0123SECRETtoken@example.com/x"),
            "SECRET",
        ),
    ] {
        assert!(!stored.contains(secret), "{stored:?} holds {secret:?}");
    }
    // A host that is itself token-shaped is not kept either.
    assert_eq!(
        summary(
            "WebFetch",
            &json!({"url": "https://k7a1b2c3d4e5f6g7h8x9.example/x"})
        ),
        None
    );
    // The same flags meaning something else: still no more than the
    // words before them.
    assert_eq!(bash("ssh -p 2222 host"), "ssh …");
    assert_eq!(bash("PASSPORT_DIR=/tmp ./run"), "./run");
}

/// Fuzz, seeded: a secret-shaped token put in any argument position
/// of a command, or any segment of a path, never reaches the summary.
#[test]
fn a_token_in_any_position_never_reaches_the_summary() {
    const ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    const SPECIAL: &[u8] = b"@:='\"`$\\";
    let words = [
        "git", "curl", "run", "x", "status", "push", "origin", "main", "a/b", "-v", "./tool",
    ];
    let mut state: u64 = 0x5eed_2026_1109;
    // A number below `below`, from a fixed-seed generator.
    let mut pick = move |below: usize| -> usize {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(state >> 33).expect("31 bits fit") % below
    };
    for round in 0..2_000 {
        // A token: a long mix of letters and digits, or a word
        // holding one of the never-kept characters.
        let len = 16 + pick(24);
        let mut token: Vec<u8> = (0..len).map(|_| ALNUM[pick(ALNUM.len())]).collect();
        token[0] = b'k';
        token[1] = b'7';
        if round % 2 == 1 {
            let at = 2 + pick(len - 2);
            token[at] = SPECIAL[pick(SPECIAL.len())];
        }
        let token = String::from_utf8(token).expect("ascii");
        let count = 1 + pick(6);
        let mut argv: Vec<String> = (0..count)
            .map(|_| words[pick(words.len())].to_string())
            .collect();
        argv.insert(pick(count + 1), token.clone());
        let command = argv.join(" ");
        let stored = summary("Bash", &json!({ "command": command })).unwrap_or_default();
        // The token's letters-and-digits stretches are what a
        // secret is; none of length 8 or more may be stored.
        for piece in token
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|piece| piece.len() >= 8)
        {
            assert!(!stored.contains(piece), "{command:?} stored {stored:?}");
        }
        // A description or a query is prose: the same token pasted
        // anywhere in it is not stored either.
        let prose = argv.join(" ");
        for (tool, field) in [("Task", "description"), ("WebSearch", "query")] {
            let stored = summary(tool, &json!({ field: prose })).unwrap_or_default();
            for piece in token
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|piece| piece.len() >= 8)
            {
                assert!(
                    !stored.contains(piece),
                    "{tool} {prose:?} stored {stored:?}"
                );
            }
        }
        let path = format!("/w/{}/f.rs", argv.join("/"));
        let read = summary("Read", &json!({ "file_path": path })).unwrap_or_default();
        let agy_read = summary("read_file", &json!({ "Path": path })).unwrap_or_default();
        let agy_edit = summary("edit_file", &json!({ "Path": path })).unwrap_or_default();
        for piece in token
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|piece| piece.len() >= 8)
        {
            assert!(!read.contains(piece), "{path:?} stored {read:?}");
            assert!(!agy_read.contains(piece), "{path:?} stored {agy_read:?}");
            assert!(!agy_edit.contains(piece), "{path:?} stored {agy_edit:?}");
        }
    }
}
