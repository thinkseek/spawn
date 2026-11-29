//! The words a tool call's summary may keep: a word, a path's segment or a
//! host that cannot be a credential, and the bounds that say so.

/// The most words a summary keeps of a command, a description or a query.
pub(super) const COMMAND_WORDS: usize = 4;

/// A word at least this long that mixes letters and digits can be a token.
const WORD_MIX_CHARS: usize = 8;

/// A path's segment (or a host's label) at least this long that mixes
/// letters and digits can be a token; shorter mixed segments are file and
/// crate names (`x86_64`, `sha256sum`, `spawn-v2`).
const SEGMENT_MIX_CHARS: usize = 16;

/// Programs whose arguments are what they print, set or pass on (`echo`,
/// `export`, `sudo`, `sshpass`, `env`): a summary keeps the program alone.
pub(super) const PROGRAM_ONLY: [&str; 11] = [
    "echo", "printf", "read", "sudo", "su", "sshpass", "passwd", "export", "eval", "set", "env",
];

/// The characters a kept word never holds: a userinfo, an assignment, a
/// quote, an expansion.
const NEVER_KEPT: &str = "@:='\"`$\\";

/// What a summary puts where it left words out.
pub(super) const MORE: &str = "…";

fn mixes_letters_and_digits(word: &str) -> bool {
    word.chars().any(|c| c.is_ascii_alphabetic()) && word.chars().any(|c| c.is_ascii_digit())
}

fn short_or_unmixed(part: &str, limit: usize) -> bool {
    part.chars().count() < limit || !mixes_letters_and_digits(part)
}

/// Can `word` be stored? Not a flag (the word after a flag may be its
/// value, and `-pSECRET` is both), not a word holding any of
/// [`NEVER_KEPT`], and not a mix of letters and digits [`WORD_MIX_CHARS`]
/// long or longer (a token), except in a path, whose segments are held to
/// [`SEGMENT_MIX_CHARS`].
///
/// What this lets through, by design: a word shorter than
/// [`WORD_MIX_CHARS`], or all letters, or all digits, in a positional slot
/// among a command's first words (`git checkout abc1234`, `mysql app`). A
/// secret of that shape there would be stored; the bound narrows what a
/// secret can look like, it does not read meaning.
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

/// Can a path's segment be stored? As a word, but held to
/// [`SEGMENT_MIX_CHARS`].
fn plain_segment(segment: &str) -> bool {
    !segment.starts_with('-')
        && !segment.chars().any(|c| NEVER_KEPT.contains(c))
        && short_or_unmixed(segment, SEGMENT_MIX_CHARS)
}

/// Can a host be stored? Like a path: no flag, nothing of [`NEVER_KEPT`],
/// each label short or unmixed (`ec2-54-12-1-2.compute.amazonaws.com`).
pub(super) fn plain_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && !host.chars().any(|c| NEVER_KEPT.contains(c))
        && host
            .split('.')
            .all(|label| short_or_unmixed(label, SEGMENT_MIX_CHARS))
}

/// Up to `most` leading plain words of `text`, and whether that is all of
/// it (nothing left out, no `…`).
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

/// A path up to its first segment that is not a plain word, and whether
/// that is all of it.
pub(super) fn plain_path(path: &str) -> (String, bool) {
    let mut kept = Vec::new();
    for (index, segment) in path.split('/').enumerate() {
        // The empty segment of a leading `/` (or of `//`) is no word.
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
