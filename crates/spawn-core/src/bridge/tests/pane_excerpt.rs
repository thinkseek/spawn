#![cfg(test)]

/// Claude Code's API-key dialog, as a pane shows it: it prints the key
/// elided, its tail still part of the secret.
const API_KEY_DIALOG_PANE: &str = "\
 Detected a custom API key in your environment\n\
\n\
 ANTHROPIC_API_KEY: sk-ant-...Zq9xW3vT0aBcDeFgHiJk\n\
\n\
 Do you want to use this API key?\n\
\n\
 \u{276f} 1. Yes\n\
   2. No (recommended)\n\
\n\
 Enter to confirm \u{b7} Esc to exit\n";

#[test]
fn a_pane_tail_excerpt_quotes_the_dialog_s_last_lines_with_the_key_redacted() {
    let excerpt =
        super::format_pane_tail_excerpt(API_KEY_DIALOG_PANE).expect("the dialog has text");
    assert!(
        excerpt.contains("Do you want to use this API key?"),
        "{excerpt}"
    );
    assert!(excerpt.contains("2. No (recommended)"), "{excerpt}");
    assert!(
        excerpt.contains(&format!("ANTHROPIC_API_KEY: {}", crate::redact::REDACTED)),
        "{excerpt}"
    );
    assert!(
        !excerpt.contains("Zq9x"),
        "the key's tail leaked: {excerpt}"
    );
    assert!(!excerpt.contains('\n'), "{excerpt}");
    // Its six non-empty lines, in order, blank lines dropped.
    assert!(
        excerpt.starts_with("Detected a custom API key"),
        "{excerpt}"
    );
    assert_eq!(excerpt.matches(" | ").count(), 5, "{excerpt}");
    assert!(
        excerpt.ends_with("Enter to confirm \u{b7} Esc to exit"),
        "{excerpt}"
    );
    // A longer pane: the last six non-empty lines only.
    let longer = format!("first line\nsecond line\n{API_KEY_DIALOG_PANE}");
    let excerpt = super::format_pane_tail_excerpt(&longer).expect("text");
    assert!(!excerpt.contains("first line"), "{excerpt}");
    assert!(!excerpt.contains("second line"), "{excerpt}");
    assert!(
        excerpt.starts_with("Detected a custom API key"),
        "{excerpt}"
    );
}

#[test]
fn a_pane_tail_excerpt_redacts_other_secrets_and_flattens_control_characters() {
    let pane = "curl -H 'Authorization: Bearer abcdefghijklmnop0123'\n\
                    DATABASE_URL=postgres://bb:hunter2secret@db/bb\n\
                    key sk-0123456789abcdefghij\there\x1b[0m done\n";
    let excerpt = super::format_pane_tail_excerpt(pane).expect("text");
    for secret in [
        "abcdefghijklmnop0123",
        "hunter2secret",
        "sk-0123456789abcdefghij",
    ] {
        assert!(!excerpt.contains(secret), "{secret} leaked: {excerpt}");
    }
    assert!(!excerpt.chars().any(char::is_control), "{excerpt:?}");
}

#[test]
fn a_pane_tail_excerpt_of_long_multibyte_text_is_cut_on_a_char_boundary() {
    let line = "命令失败：没有这个文件 ✽ ".repeat(40);
    let pane = format!("{line}\n{line}\n{line}\n最后一行：选择 1 或 2\n");
    let excerpt = super::format_pane_tail_excerpt(&pane).expect("text");
    assert!(
        excerpt.len() <= super::PANE_TAIL_EXCERPT_MAX_BYTES,
        "{}",
        excerpt.len()
    );
    // The front is cut, so the bottom of the pane stays whole.
    assert!(excerpt.starts_with("..."), "{excerpt}");
    assert!(
        excerpt.ends_with("没有这个文件 ✽ | 最后一行：选择 1 或 2"),
        "{excerpt}"
    );
    // A short pane is not cut.
    assert_eq!(
        super::format_pane_tail_excerpt(" short \n").as_deref(),
        Some("short")
    );
}

#[test]
fn a_pane_tail_excerpt_drops_a_wide_tui_border_and_keeps_the_dialog_s_bottom() {
    const WIDTH: usize = 120;
    let rule = "\u{2500}".repeat(WIDTH - 2);
    let mut lines = vec![format!("\u{256d}{rule}\u{256e}")];
    for text in API_KEY_DIALOG_PANE.lines() {
        lines.push(format!("\u{2502}{text:<width$}\u{2502}", width = WIDTH - 2));
        lines.push(format!("\u{2502}{rule}\u{2502}"));
    }
    lines.push(format!("\u{2570}{rule}\u{256f}"));
    lines.push("\u{2501}".repeat(WIDTH));
    let pane = lines.join("\n");
    let excerpt = super::format_pane_tail_excerpt(&pane).expect("text");
    assert!(
        excerpt.len() <= super::PANE_TAIL_EXCERPT_MAX_BYTES,
        "{}",
        excerpt.len()
    );
    for text in [
        "Do you want to use this API key?",
        "\u{276f} 1. Yes",
        "2. No (recommended)",
    ] {
        assert!(excerpt.contains(text), "{text} missing: {excerpt}");
    }
    assert!(
        excerpt.ends_with("Enter to confirm \u{b7} Esc to exit"),
        "{excerpt}"
    );
    assert!(!excerpt.contains('\u{2500}'), "{excerpt}");
    assert!(!excerpt.contains('\u{2502}'), "{excerpt}");
    assert!(
        !excerpt.contains("Zq9x"),
        "the key's tail leaked: {excerpt}"
    );
    // Short lines of text that start with a rule character stay.
    let cli = "usage: spawn --help\n--help\n-1\n42\n---\n";
    assert_eq!(
        super::format_pane_tail_excerpt(cli).as_deref(),
        Some("usage: spawn --help | --help | -1 | 42")
    );
    // A run of `─` inside a line is kept to 3.
    assert_eq!(
        super::format_pane_tail_excerpt(
            "title \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500} end\n"
        )
        .as_deref(),
        Some("title \u{2500}\u{2500}\u{2500} end")
    );
}

#[test]
fn a_blank_pane_has_no_tail_excerpt() {
    for pane in ["", "\n\n", "   \n\t\n \x1b \n"] {
        assert_eq!(super::format_pane_tail_excerpt(pane), None, "{pane:?}");
    }
}

/// The review's regression for #357: a key in a factory pane's excerpt,
/// whole, with one marker and with none, at `cols` columns.
fn assert_review_key_stays_out_of_pane_excerpt(cols: u16) {
    use crate::tui::{RawStyledSnapshot, SnapshotObservation, TerminalLiveState, TuiSnapshot};

    // 97 hash-derived bytes encoded as 64, 64 and 4 base64 characters.
    let rows = [
        "X8mrDVvBczHyGbVQvn6burOLwJYNNkeRH7cMsYClWWIh5I1R0ufk8JHqPYdph8JF",
        "niV2P12PwnoKZ+B0tqMPI25C3tDmukgOiBd4n9m/khal4Z9N329t62jmTHY97IhH",
        "FQ==",
    ];
    let begin = "-----BEGIN RSA PRIVATE KEY-----";
    let end = "-----END RSA PRIVATE KEY-----";
    let mut surviving = Vec::new();
    let fragments: Vec<&str> = rows
        .iter()
        .flat_map(|row| {
            let (head, tail) = row.split_at(row.len().min(usize::from(cols)));
            [head, tail].into_iter().filter(|chunk| !chunk.is_empty())
        })
        .collect();
    for (name, first, last) in [
        ("whole", Some(begin), Some(end)),
        ("BEGIN only", Some(begin), None),
        ("END only", None, Some(end)),
        ("middle/markerless", None, None),
    ] {
        let lines: Vec<_> = first
            .into_iter()
            .chain(fragments.iter().copied())
            .chain(last)
            .collect();
        let paint = format!("\x1b[H\x1b[2J{}\x1b[?9001l", lines.join("\r\n"));
        let snapshot = TuiSnapshot::from_styled_vt(
            RawStyledSnapshot {
                address: "t1",
                cols,
                rows: 24,
                live_state: TerminalLiveState::Live { pid: None },
                title: None,
                raw_vt: &paint,
            },
            SnapshotObservation::default(),
        );
        let pane = snapshot.plain_text();
        assert_eq!(pane, lines.join("\n"));
        let excerpt = super::format_pane_tail_excerpt(&pane).unwrap();
        // The short final row has no context in a markerless read.
        let leaked = fragments
            .iter()
            .filter(|fragment| {
                (name != "middle/markerless" || **fragment != rows[2])
                    && excerpt.contains(**fragment)
            })
            .count();
        if leaked > 0 {
            surviving.push((name, leaked));
        }
    }
    assert!(
        surviving.is_empty(),
        "(view, leaked fragments) at {cols} columns: {surviving:?}"
    );
}

#[test]
fn pr357_review_key_stays_out_of_pane_excerpt_at_200_columns() {
    assert_review_key_stays_out_of_pane_excerpt(200);
}

#[test]
#[ignore = "wrapped rows: closed by #359 (pinned agent terminal size)"]
fn pr357_review_wrapped_key_stays_out_of_pane_excerpt() {
    assert_review_key_stays_out_of_pane_excerpt(58);
}

fn pr357_round3_excerpt(lines: &[&str]) -> String {
    use crate::tui::{RawStyledSnapshot, SnapshotObservation, TerminalLiveState, TuiSnapshot};

    assert!(lines.iter().all(|line| line.chars().count() < 200));
    let paint = format!("\x1b[H\x1b[2J{}\x1b[?9001l", lines.join("\r\n"));
    let snapshot = TuiSnapshot::from_styled_vt(
        RawStyledSnapshot {
            address: "t1",
            cols: 200,
            rows: 24,
            live_state: TerminalLiveState::Live { pid: None },
            title: None,
            raw_vt: &paint,
        },
        SnapshotObservation::default(),
    );
    let pane = snapshot.plain_text();
    assert_eq!(pane, lines.join("\n"));
    super::format_pane_tail_excerpt(&pane).unwrap()
}

#[test]
fn pr357_round3_inline_end() {
    // The last two rows of a 121-byte SHA-256-counter fixture, as printed
    // by tail -n 3 fake-ec.pem | paste -sd ' ' -.
    let full = "clpZXRr1uYEgZwhFbD5mseYod1hfhpZBjRIVFiAlWS0zGeCcDqfiMPnkNB80lPte";
    let tail = "95h5fzQ26zUcP92uE3t93LfIrNlI1Vr0gQ==";
    let output = format!("{full} {tail} -----END EC PRIVATE KEY-----");
    let excerpt = pr357_round3_excerpt(&["$ tail -n 3 fake-ec.pem | paste -sd ' ' -", &output]);
    assert!(
        !excerpt.contains(full) && !excerpt.contains(tail.trim_end_matches('=')),
        "{excerpt:?}"
    );
}

#[test]
fn pr357_round3_pgp_end_with_checksum() {
    // Final two payload rows and CRC-24 of 400 SHA-256-counter bytes.
    let full = "cSK2M+wNblVk50lykvXL0q6mb+NFKPTO0b6+6JKbVLxafxpigv1vXuP5AcpRTcl2";
    let tail = "5sEJFu/sT3n7eidbBJge1g==";
    let excerpt =
        pr357_round3_excerpt(&[full, tail, "=HCeX", "-----END PGP PRIVATE KEY BLOCK-----"]);
    assert!(!excerpt.contains(tail.trim_end_matches('=')), "{excerpt:?}");
}

#[test]
fn pr357_round3_preserves_prose_after_begin() {
    let line = "42:An RSA key begins with -----BEGIN RSA PRIVATE KEY----- and ends with a matching footer.";
    assert_eq!(
        crate::redact::redact(line),
        "42:An RSA key begins with [redacted] and ends with a matching footer."
    );
}

#[test]
fn pr357_round5_full_row_above_short_tail() {
    let full = "A".repeat(64);
    let end = "-----END RSA PRIVATE KEY-----";
    for (prefix, footer) in [
        ("+", format!("+{end}")),
        ("", format!("'{end}'")),
        ("", format!("foo {end}")),
    ] {
        let row = format!("{prefix}{full}");
        let tail = format!("{prefix}QQ==");
        let excerpt = pr357_round3_excerpt(&[&row, &tail, &footer]);
        assert!(!excerpt.contains(full.as_str()), "{excerpt:?}");
    }
}

#[test]
fn pr357_round5_preserves_inline_reference() {
    for (input, expected) in [
        (
            "See 42:Permissions -----END RSA PRIVATE KEY----- in the example.",
            "See 42:Permissions [redacted] in the example.",
        ),
        (
            "-----BEGIN RSA PRIVATE KEY----- 42:Permissions",
            "[redacted] 42:Permissions",
        ),
    ] {
        assert_eq!(crate::redact::redact(input), expected);
    }
}

#[test]
fn pr357_round5_preserves_non_checksum_output() {
    let input = "= 2026\nAn RSA key ends with -----END RSA PRIVATE KEY----- here.";
    let expected = "= 2026\nAn RSA key ends with [redacted] here.";
    assert_eq!(crate::redact::redact(input), expected);
}

#[test]
fn pr357_round5_preserves_heading_by_marker_prose() {
    for (input, expected) in [
        (
            "Deployment\nAn RSA key ends with -----END RSA PRIVATE KEY----- here.",
            "Deployment\nAn RSA key ends with [redacted] here.",
        ),
        (
            "-----BEGIN RSA PRIVATE KEY----- and more\nDeployment\nis scheduled.",
            "[redacted] and more\nDeployment\nis scheduled.",
        ),
    ] {
        assert_eq!(crate::redact::redact(input), expected);
    }
}
