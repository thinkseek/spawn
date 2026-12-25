//! Unit tests for the SWE dataset pattern redactor (excluded from prod LOC).

use serde_json::json;
use spawn_postgres::swe_redact::{Counts, redact_text, redact_value};

#[test]
fn secrets_tokens_and_bearer() {
    // Tokens are assembled at runtime so no complete provider-shaped secret
    // literal is stored in the repository (push-protection friendly).
    let cases = [
        format!("token = \"{}\"", "a".repeat(16)),
        "password: hunter2hunter2".to_string(),
        format!("Authorization: Bearer sk-ant-api03-{}", "b".repeat(36)),
        format!("ghp_{}", "c".repeat(36)),
        format!("github_pat_{}", "d".repeat(60)),
        format!("xoxb-{}-{}", "1".repeat(10), "e".repeat(24)),
        format!("AKIA{}", "F".repeat(16)),
        format!("AIza{}", "G".repeat(35)),
        format!(
            "{}.{}.{}",
            "eyJhbGciOiJIUzI1NiJ9",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
        ),
    ];
    for input in &cases {
        let r = redact_text(input);
        assert!(r.text.contains("[SECRET]"), "{} => {}", input, r.text);
        assert!(r.counts.secrets >= 1, "{input}");
    }
    let pw = format!("pbkdf2{}secret", "x");
    let url = format!("postgres://spawn_reader:{pw}@127.0.0.1:5432/spawn");
    let r = redact_text(&url);
    assert!(r.text.starts_with("[SECRET]") && !r.text.contains(&pw));
    assert_eq!(r.counts.secrets, 1);
}

#[test]
fn emails_and_scp_git() {
    let r = redact_text("contact owner@example.com now");
    assert_eq!(r.text, "contact [EMAIL] now");
    assert_eq!(r.counts.emails, 1);
    let r = redact_text("git@github.com:thinkseek/spawn.git");
    assert!(r.text.contains("[REPO_URL]"));
    assert_eq!(r.counts.repo_urls, 1);
    assert_eq!(r.counts.emails, 0);
}

#[test]
fn hosts_ips_but_not_event_names_or_script_files() {
    let r = redact_text("edge 10.13.23.252:5432 and 2605:340:cd52:411::1 and gcp-edge.flora.chat");
    assert!(!r.text.contains("10.13.23.252") && !r.text.contains("2605:340"));
    assert!(r.text.contains("[HOST]"));
    assert_eq!(r.counts.hosts, 3);
    let r = redact_text("ran tool.failed and 001.sh and check-python.sh");
    assert_eq!(r.counts.hosts, 0, "{}", r.text);
    assert!(r.text.contains("tool.failed") && r.text.contains("001.sh"));
}

#[test]
fn home_and_host_paths() {
    let r =
        redact_text("logs /home/tiger/.local/x and /data00/home/chenkailun.c/y and /data01/secret");
    assert!(!r.text.contains("tiger") && !r.text.contains("chenkailun"));
    assert_eq!(r.counts.home_paths, 2);
    assert_eq!(r.counts.host_paths, 1);
}

#[test]
fn private_urls_redacted_public_kept() {
    let r = redact_text("see https://gw.flora.chat/api/x and https://github.com/thinkseek/spawn");
    assert!(r.text.contains("[REPO_URL]"));
    assert!(r.text.contains("github.com/thinkseek/spawn"));
    assert_eq!(r.counts.repo_urls, 1);
}

#[test]
fn json_values_walk_and_host_keys_masked() {
    let (out, counts) = redact_value(json!({
        "host": "n13-023-252",
        "note": "mail a@b.co from /home/tiger/x",
        "nested": {"token": "abcdef1234567890"},
        "items": ["10.0.0.1"]
    }));
    let s = out.to_string();
    for m in ["[HOST_ID]", "[EMAIL]", "[HOME_PATH]", "[SECRET]", "[HOST]"] {
        assert!(s.contains(m), "missing {m} in {s}");
    }
    assert!(counts.secrets >= 1 && counts.emails >= 1 && counts.home_paths >= 1);
    assert!(counts.hosts >= 2);
}

#[test]
fn plain_text_stable() {
    let r = redact_text("plain prose with no sensitive data at all");
    assert_eq!(r.counts, Counts::default());
    assert_eq!(r.text, "plain prose with no sensitive data at all");
}
