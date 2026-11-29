#![cfg(test)]
//! The plain words a command's summary keeps, and where it stops.

use super::summary;
use serde_json::json;

/// The lead's bound (structural, not a list of shapes): a command
/// keeps its leading plain words, at most four.
#[test]
fn a_command_keeps_its_leading_plain_words_only() {
    let bash = |command: &str| summary("Bash", &json!({ "command": command })).unwrap_or_default();
    assert_eq!(bash("cargo test -p spawn-cli"), "cargo test …");
    assert_eq!(bash("git clone https://T@x"), "git clone …");
    assert_eq!(
        bash("B=/home/ckl/.local/share/spawn-rsi/bin/spawn; $B tail --session x"),
        "spawn tail …"
    );
    assert_eq!(bash("cd /w && cargo build --release"), "cargo build …");
    assert_eq!(bash("RUST_LOG=debug cargo run"), "cargo run");
    assert_eq!(bash("git status"), "git status");
    assert_eq!(bash("ls crates/spawn-core/src"), "ls crates/spawn-core/src");
    assert_eq!(bash("make a b c d e"), "make a b c …", "four words at most");
    assert_eq!(
        bash("git diff | head"),
        "git diff …",
        "the command ends at a pipe"
    );
    assert_eq!(
        bash("git status\ngit diff"),
        "git status …",
        "the first line only"
    );
    assert_eq!(bash("python3 - <<'EOF'\nprint(1)\nEOF"), "python3 …");
    assert_eq!(
        bash("cat a1b2c3d4e5f6g7h8i9"),
        "cat …",
        "a long mix of letters and digits"
    );
    assert_eq!(
        bash("cat abcdefghijklmnopqrstu"),
        "cat abcdefghijklmnopqrstu",
        "a long word"
    );
    assert_eq!(bash("$SECRET_CMD run"), "…", "nothing plain to keep");
    // Each never-kept character on its own, in a word short enough
    // that no other rule stops it.
    for c in ['@', ':', '=', '\'', '"', '`', '$', '\\'] {
        let word = format!("ab{c}cd");
        assert_eq!(bash(&format!("git {word} x")), "git …", "{word:?}");
    }
    assert_eq!(
        bash("cat target/debug/build/x-0123456789abcdef01/out"),
        "cat …",
        "a path with a long mixed segment"
    );
    // Paths, patterns and descriptions are bounded the same way.
    assert_eq!(
        summary("Read", &json!({"file_path": "/a/tok0123456789abcdef/b.rs"})).as_deref(),
        Some("/a/…")
    );
    assert_eq!(
        summary("Grep", &json!({"pattern": "token=", "path": "crates"})).as_deref(),
        Some("… in crates")
    );
    assert_eq!(
        summary(
            "Task",
            &json!({"description": "use key a1b2c3d4e5f6g7h8i9 here"})
        )
        .as_deref(),
        Some("use key …")
    );
    assert_eq!(
        summary(
            "WebSearch",
            &json!({"query": "why does sk1a2b3c4d5e6f7g8h9 fail"})
        )
        .as_deref(),
        Some("why does …")
    );
}

/// The lead's narrowing on 04a816cc: a letters-and-digits mix of 8
/// stops a command (a path's segments keep the 16 rule), and what a
/// command is left to keep after it is written down.
#[test]
fn a_mix_of_eight_stops_a_word_and_a_path_segment_keeps_sixteen() {
    let bash = |command: &str| summary("Bash", &json!({ "command": command })).unwrap_or_default();
    assert_eq!(bash("git checkout ab12cd34"), "git checkout …");
    assert_eq!(bash("mysql app hunter22 x"), "mysql app …");
    // A path's segment of 8 to 15 mixed characters is a name.
    assert_eq!(bash("ls crates/ab12cd34ef/x"), "ls crates/ab12cd34ef/x");
    assert_eq!(bash("ls crates/ab12cd34ef56gh78/x"), "ls …");
    assert_eq!(
        summary("Read", &json!({"file_path": "a/sha256sum/v2x86x64/b.rs"})).as_deref(),
        Some("a/sha256sum/v2x86x64/b.rs")
    );
    assert_eq!(
        summary(
            "WebFetch",
            &json!({"url": "https://ec2-54-12-1-2.compute.amazonaws.com/x"})
        )
        .as_deref(),
        Some("ec2-54-12-1-2.compute.amazonaws.com")
    );
    // A path's segment is held to the never-kept characters and
    // the flag rule as a word is, however short.
    for segment in [
        "ab@cd", "u:pw", "k=v", "a'b", "a\"b", "a`b", "$X", "a\\b", "-p",
    ] {
        assert_eq!(
            summary("Read", &json!({"file_path": format!("/a/{segment}/b.rs")})).as_deref(),
            Some("/a/…"),
            "{segment:?}"
        );
    }
    // The residual, by design: shorter than 8, or unmixed, in a
    // positional slot, is kept.
    assert_eq!(bash("git checkout abc1234"), "git checkout abc1234");
    assert_eq!(bash("mysql app hunter"), "mysql app hunter");
    assert_eq!(bash("cat 12345678901234567890"), "cat 12345678901234567890");
}

/// Programs whose arguments are what they print, set or pass on
/// keep the program word alone.
#[test]
fn a_program_that_passes_its_arguments_on_keeps_its_name_only() {
    let bash = |command: &str| summary("Bash", &json!({ "command": command })).unwrap_or_default();
    for program in [
        "echo", "printf", "read", "sudo", "su", "sshpass", "passwd", "export", "eval", "set",
    ] {
        assert_eq!(
            bash(&format!("{program} hunter x")),
            format!("{program} …"),
            "{program}"
        );
        assert_eq!(bash(program), program, "{program} alone is whole");
    }
    assert_eq!(bash("/usr/bin/sudo systemctl restart x"), "/usr/bin/sudo …");
    // rev-e on 69522339: `env`'s arguments are assignments and a
    // program, as `sudo`'s are.
    assert_eq!(bash("env hunter2 ls"), "env …");
    assert_eq!(bash("env FOO=1 cargo test"), "env …");
    assert_eq!(bash("cd /w && echo hunter"), "echo …");
    assert_eq!(
        bash("git status"),
        "git status",
        "other programs keep their words"
    );
}
