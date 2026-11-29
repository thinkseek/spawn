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
