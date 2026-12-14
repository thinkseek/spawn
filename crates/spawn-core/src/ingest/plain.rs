//! The words a tool call's summary may keep: a word, a path's segment or a

pub(super) const COMMAND_WORDS: usize = 4;

const WORD_MIX_CHARS: usize = 8;

const SEGMENT_MIX_CHARS: usize = 16;

pub(super) const PROGRAM_ONLY: [&str; 11] = [
    "echo", "printf", "read", "sudo", "su", "sshpass", "passwd", "export", "eval", "set", "env",
];

const NEVER_KEPT: &str = "@:='\"`$\\";

pub(super) const MORE: &str = "…";

fn mixes_letters_and_digits(word: &str) -> bool {
    word.chars().any(|c| c.is_ascii_alphabetic()) && word.chars().any(|c| c.is_ascii_digit())
}

fn short_or_unmixed(part: &str, limit: usize) -> bool {
    part.chars().count() < limit || !mixes_letters_and_digits(part)
}

pub(super) fn plain_word(word: &str) -> bool {
    if word.is_empty() || word.starts_with('-') {
        return false;
    }
    if word.chars().any(|c| NEVER_KEPT.contains(c)) {
        return false;
    }
    if word.contains('/') {
        word.split('/')
            .all(|segment| short_or_unmixed(segment, SEGMENT_MIX_CHARS))
    } else {
        short_or_unmixed(word, WORD_MIX_CHARS)
    }
}

fn plain_segment(segment: &str) -> bool {
    !segment.starts_with('-')
        && !segment.chars().any(|c| NEVER_KEPT.contains(c))
        && short_or_unmixed(segment, SEGMENT_MIX_CHARS)
}

pub(super) fn plain_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && !host.chars().any(|c| NEVER_KEPT.contains(c))
        && host
            .split('.')
            .all(|label| short_or_unmixed(label, SEGMENT_MIX_CHARS))
}

pub(super) fn plain_words(text: &str, most: usize) -> (String, bool) {
    let mut kept = Vec::new();
    let mut words = text.split_whitespace().peekable();
    while let Some(word) = words.peek() {
        if kept.len() == most || !plain_word(word) {
            break;
        }
        kept.push(*word);
        words.next();
    }
    let complete = words.peek().is_none();
    (with_more(&kept.join(" "), !complete), complete)
}

pub(super) fn with_more(kept: &str, more: bool) -> String {
    match (kept.is_empty(), more) {
        (true, _) => MORE.to_string(),
        (false, true) => format!("{kept} {MORE}"),
        (false, false) => kept.to_string(),
    }
}

pub(super) fn plain_path(path: &str) -> (String, bool) {
    let mut kept = Vec::new();
    for (index, segment) in path.split('/').enumerate() {
        if !(segment.is_empty() || plain_segment(segment)) {
            let lead = kept.join("/");
            let shown = if index == 0 {
                MORE.to_string()
            } else {
                format!("{lead}/{MORE}")
            };
            return (shown, false);
        }
        kept.push(segment);
    }
    (path.to_string(), true)
}
