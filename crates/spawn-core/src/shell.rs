//! Building shell command strings for external CLIs.

/// Quote one argv element for `sh -c`.
pub fn shell_quote(text: &str) -> String {
    let mut word = String::with_capacity(text.len() + 2);
    word.push('\'');
    for character in text.chars() {
        if character == '\'' {
            word.push_str("'\\''");
        } else {
            word.push(character);
        }
    }
    word.push('\'');
    word
}

/// Join argv into one shell command string.
pub fn shell_join(argv: &[String]) -> String {
    argv.iter()
        .map(|element| shell_quote(element))
        .collect::<Vec<String>>()
        .join(" ")
}
