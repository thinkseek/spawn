//! Credentials out of the free text the log keeps.
//!
//! Engine errors, screen lines and command failures are stored as written,
//! and an engine prints whatever it was given: a token in a failed `curl`, a
//! password in a database URL. [`redact`] replaces the obvious shapes with
//! [`REDACTED`] before such text reaches the log; [`redact_event`] applies
//! it to every free-text field of an event. The stores call it on append,
//! so no writer can forget it.
//!
//! What counts as obvious:
//!
//! - API keys by their prefix: `sk-…`, `ghp_…` (and GitHub's other `gh?_`
//!   tokens), `github_pat_…`, `AKIA…` (AWS access key ids);
//! - an `sk-` key shown elided, as Claude Code's API-key dialog prints it:
//!   `sk-ant-...` (or `…`) and the key's last characters;
//! - `Bearer <token>`;
//! - a credential header's value: `Authorization:` and
//!   `Proxy-Authorization:` whatever the scheme (`Basic …`, `token …`, a
//!   raw value; the scheme word stays), `Cookie:`, and any header whose name
//!   ends in `-token`, `-key`, `-secret` or `-password` (`x-api-key`,
//!   `PRIVATE-TOKEN`, `X-Auth-Token`);
//! - the password of a URL's userinfo, `scheme://user:pass@` (the user
//!   stays); a password may hold `@` or `/`: the userinfo ends at the last
//!   `@` before the query;
//! - the value of an assignment whose name ends in `TOKEN`, `SECRET`,
//!   `KEY`, `AUTH`, `CREDENTIALS` or `COOKIE`, or holds `PASS` (so
//!   `PASSWORD`, `PASSWD`) or `PWD`, any case (`PGPASSWORD=…`, `DB_PASS=…`, `api_key=…`,
//!   `--token=…`, `?token=…&`);
//! - a JSON string under such a key (`"token": "…"`, `"password": "…"`);
//! - a credential flag's value: `-u`/`--user user:pass` (the user stays),
//!   `--password v`, `sshpass -p v`, and `-pv` on a `mysql`/`mariadb`
//!   command line.
//! - a PEM private key (OPENSSH, RSA, EC, DSA, ENCRYPTED, PKCS#8, PGP): a
//!   whole `-----BEGIN … PRIVATE KEY-----` to `-----END …-----` block; a
//!   marker without its pair (cut off, scrolled away, in another read) with
//!   the key's base64 rows beside it; and, anywhere, a row only a key
//!   explains (60 or more base64 characters of both cases) with the key
//!   rows beside it. A row may sit behind a terminal's gutter: spaces,
//!   `│ ┃ ║ |` and `⎿` around it, and line numbers followed by `→`, `:`
//!   or one of those. A terminal narrower than a key wraps its rows: a long
//!   row and the shorter key row it wraps into are read as one.

use std::borrow::Cow;

use serde_json::Value;

use crate::event::EventKind;

/// What a credential is replaced with.
pub const REDACTED: &str = "[redacted]";

/// `text` with every credential of an obvious shape replaced by
/// [`REDACTED`]. Text without one comes back unchanged.
pub fn redact(text: &str) -> String {
    let text = private_keys(text);
    let text = prefixed_keys(&text);
    let text = bearer(&text);
    let text = headers(&text);
    let text = userinfo(&text);
    let text = json_keys(&text);
    let text = flags(&text);
    assignments(&text)
}

/// Redact the free-text fields of `kind`: engine and command errors,
/// screen evidence, a tool call's summary of its input, and the text an
/// observation quotes. Identifiers,
/// paths and control records (which carry mission sources and prompts the
/// folds read back) are left as they are.
pub fn redact_event(kind: &mut EventKind) {
    let clean = |text: &mut String| *text = redact(text);
    match kind {
        EventKind::ToolFailed { error, .. }
        | EventKind::TurnFailed { error, .. }
        | EventKind::ExecutionEndStalled { error, .. }
        | EventKind::CommandFinished {
            error: Some(error), ..
        } => clean(error),
        EventKind::ScreenObserved { evidence, .. } => clean(evidence),
        EventKind::ToolStarted {
            summary: Some(summary),
            summary_whole,
            ..
        } => {
            // A summary the redactor changed is no longer the call's whole
            // input: two calls with different secrets would read the same.
            let before = summary.clone();
            clean(summary);
            if *summary != before {
                *summary_whole = false;
            }
        }
        EventKind::ObservationRecorded { observation } => {
            if let Some(text) = observation.human_question.as_mut() {
                clean(text);
            }
            if let Some(text) = observation.attention_reason.as_mut() {
                clean(text);
            }
            if let Some(evidence) = observation.evidence.as_mut() {
                redact_strings(evidence);
            }
        }
        EventKind::AgentObserved {
            summary, metadata, ..
        } => {
            if let Some(text) = summary.as_mut() {
                clean(text);
            }
            redact_strings(metadata);
        }
        EventKind::AgentQueueUpdated { summary, error, .. } => {
            if let Some(text) = summary.as_mut() {
                clean(text);
            }
            if let Some(text) = error.as_mut() {
                clean(text);
            }
        }
        _ => {}
    }
}

fn redact_strings(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact(text),
        Value::Array(items) => items.iter_mut().for_each(redact_strings),
        Value::Object(fields) => fields.values_mut().for_each(redact_strings),
        _ => {}
    }
}

/// Bytes that continue a token or an identifier: a match must not start
/// inside one.
fn word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// Every cut below is at an ASCII byte, so the pieces stay UTF-8.
fn text_of(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

fn starts_with_ignoring_case(bytes: &[u8], at: usize, word: &str) -> bool {
    bytes
        .get(at..at + word.len())
        .is_some_and(|slice| slice.eq_ignore_ascii_case(word.as_bytes()))
}

/// A key's full row holds at least this many base64 characters (64 in a PEM
/// file, 70 in an OpenSSH key); a shorter one is a key's only as its last.
const KEY_ROW: usize = 8;
/// A key's last row can be this short, padding included: `QQ==`.
const KEY_LAST_ROW: usize = 2;
/// A row of both cases this long only a key explains, marker or not.
const STRAY_KEY_ROW: usize = 60;
/// A terminal narrower than a key's rows wraps each into lines of its width
/// and a shorter rest, with or without newlines. A key row this long, without
/// padding, continues onto a key row below it whose line is no longer, and on
/// while its lines are as wide as the first: they are read as one row.
const WRAPPED_ROW: usize = 16;

/// PEM private keys, in one pass that copies `text` only from its first
/// change. A `BEGIN` goes as one [`REDACTED`] to the first `END` after it,
/// whatever its label. A marker without its pair goes with the key's rows
/// beside it ([`Row`]): full rows, and the key's last row, which may be short,
/// touching the `END` or ending the rows after the `BEGIN`. Rows go whole,
/// gutter and all. Each text is redacted on its own, so the middle of a key
/// read in three parts has no marker: a row only a key explains
/// ([`stray_rows`]) goes wherever it is, and counts as a marker for the rows
/// beside it. Unlike the node's rule, and failing closed: wrapped rows are
/// read whole, base64 on a marker's own line goes, and VT and U+0085 are gutter.
fn private_keys(text: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0;
    let mut cut = |start: usize, stop: usize| {
        out.push_str(&text[copied..start]);
        out.push_str(REDACTED);
        copied = stop;
    };
    let mut at = 0;
    // Once a BEGIN finds no END after it, no later one looks again.
    let mut ends_left = true;
    while let Some((start, stop, begins)) = pem_marker(text, at, &["BEGIN ", "END "]) {
        let end = if begins && ends_left {
            pem_marker(text, stop, &["END "])
        } else {
            None
        };
        ends_left &= !begins || end.is_some();
        let (from, to) = match (begins, end) {
            (true, Some((_, end, _))) => (start, end),
            (true, None) => (start, rows_below(text, stop, text.len())),
            (false, _) => (rows_above(text, at, start), stop),
        };
        stray_rows(text, at, from, &mut cut);
        cut(from, to);
        at = to;
    }
    stray_rows(text, at, text.len(), &mut cut);
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

/// The first PEM private-key marker from `from` whose word is one of `words`
/// (`BEGIN `, `END `): where it starts and stops, and whether it begins a key.
/// Its label is upper-case letters, digits and spaces ending in `PRIVATE KEY`
/// or `PRIVATE KEY BLOCK`.
fn pem_marker(text: &str, from: usize, words: &[&str]) -> Option<(usize, usize, bool)> {
    let mut at = from;
    while let Some(found) = text[at..].find("-----") {
        let start = at + found;
        at = start + 1;
        let after = &text[start + 5..];
        let Some(word) = words.iter().copied().find(|word| after.starts_with(word)) else {
            continue;
        };
        let label = &after[word.len()..];
        let length = label
            .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == ' '))
            .unwrap_or(label.len());
        let name = &label[..length];
        if name
            .strip_suffix(" BLOCK")
            .unwrap_or(name)
            .ends_with("PRIVATE KEY")
            && label[length..].starts_with("-----")
        {
            return Some((
                start,
                text.len() - label.len() + length + 5,
                word == "BEGIN ",
            ));
        }
    }
    None
}

/// Where the key rows below `from` stop, within `text[..limit]`: the rest of
/// `from`'s line, then full rows and a last row that may be short.
fn rows_below(text: &str, from: usize, limit: usize) -> usize {
    let mut stop = text[from..limit]
        .find('\n')
        .map_or(limit, |found| from + found);
    while stop < limit {
        let row = Row::down(text, stop + 1, limit);
        if row.length < KEY_LAST_ROW {
            break;
        }
        stop = row.stop;
        if row.length < KEY_ROW {
            break;
        }
    }
    stop
}

/// Where the key rows above `to` start, within `text[limit..]` (the text
/// since the last cut): full rows, and the two rows nearest `to`'s line, which
/// may be short (a key's last row, and the rest of the row above it that a
/// narrow terminal wrapped and a read cut off), with `to`'s line from its
/// start (an `END` line's gutter); `to` itself when no key row is there. A row
/// only a key explains counts as a marker: the row above it may be short too.
fn rows_above(text: &str, limit: usize, to: usize) -> usize {
    let Some(found) = text[limit..to].rfind('\n') else {
        return to;
    };
    let (mut start, mut stop, mut least) = (to, limit + found, KEY_LAST_ROW);
    loop {
        let row = Row::up(text, limit, stop);
        if row.length < least {
            break;
        }
        least = if start == to || row.stray() {
            KEY_LAST_ROW
        } else {
            KEY_ROW
        };
        start = row.start;
        if row.start == limit {
            break;
        }
        stop = row.start - 1;
    }
    start
}

/// Hands `cut` each row of `text[from..to]` that only a key explains
/// ([`Row::stray`]), with the key rows beside it as beside a marker.
fn stray_rows(text: &str, mut from: usize, to: usize, cut: &mut impl FnMut(usize, usize)) {
    let mut at = from;
    while at < to {
        let line = text[at..to].find('\n').map_or(to, |found| at + found);
        // A shorter line neither wraps nor is long enough alone.
        if line - at < WRAPPED_ROW {
            at = line + 1;
            continue;
        }
        let row = Row::down(text, at, to);
        if row.stray() {
            let start = rows_above(text, from, row.start);
            from = rows_below(text, row.stop, to);
            cut(start, from);
            at = from + 1;
        } else {
            at = row.stop + 1;
        }
    }
}

/// One of a key's rows as read: a line, and the lines it wraps into joined
/// ([`WRAPPED_ROW`]), with a box's right border a terminal wrapped onto a line
/// of its own ([`border`]). Its span in the text, its base64 characters (none
/// for a line of other text), and whether they hold upper and lower case.
struct Row {
    start: usize,
    stop: usize,
    length: usize,
    cases: (bool, bool),
}

impl Row {
    /// The row whose first line starts at `start`, within `text[..limit]`.
    fn down(text: &str, start: usize, limit: usize) -> Self {
        let line_stop = |at: usize| text[at..limit].find('\n').map_or(limit, |found| at + found);
        let mut row = Self::new(start, line_stop(start));
        let mut line = &text[start..row.stop];
        let width = line.chars().count();
        let mut token = key_row(line);
        while let Some(part) = token {
            row.add(part);
            // Only a line as wide as the first, the terminal's, goes on.
            if row.stop == limit || line.chars().count() != width {
                break;
            }
            let next_stop = line_stop(row.stop + 1);
            let next = &text[row.stop + 1..next_stop];
            token = key_row(next).filter(|_| wraps(line, part, next));
            if token.is_some() || border(next) {
                (line, row.stop) = (next, next_stop);
            }
        }
        row
    }

    /// The row whose last line stops at `stop`, within `text[limit..]`.
    fn up(text: &str, limit: usize, stop: usize) -> Self {
        let line_start = |at: usize| {
            text[limit..at]
                .rfind('\n')
                .map_or(limit, |found| limit + found + 1)
        };
        let mut row = Self::new(line_start(stop), stop);
        let mut line = &text[row.start..stop];
        if border(line) && row.start > limit {
            let above = line_start(row.start - 1);
            (line, row.start) = (&text[above..row.start - 1], above);
        }
        let mut token = key_row(line);
        // Above the row's last line, only lines as wide as the one below.
        let mut last = true;
        while let Some(part) = token {
            row.add(part);
            if row.start == limit {
                break;
            }
            let above_start = line_start(row.start - 1);
            let above = &text[above_start..row.start - 1];
            token = key_row(above).filter(|upper| {
                wraps(above, upper, line) && (last || above.chars().count() == line.chars().count())
            });
            if token.is_some() {
                (line, row.start, last) = (above, above_start, false);
            }
        }
        row
    }

    const fn new(start: usize, stop: usize) -> Self {
        Self {
            start,
            stop,
            length: 0,
            cases: (false, false),
        }
    }

    fn add(&mut self, part: &str) {
        self.length += part.len();
        self.cases.0 |= part.bytes().any(|byte| byte.is_ascii_uppercase());
        self.cases.1 |= part.bytes().any(|byte| byte.is_ascii_lowercase());
    }

    /// Only a key explains it: [`STRAY_KEY_ROW`] base64 characters or more,
    /// with both cases. No hex digest has both, and a base64 SHA-256 is 44
    /// characters.
    const fn stray(&self) -> bool {
        self.length >= STRAY_KEY_ROW && self.cases.0 && self.cases.1
    }
}

/// Whether `line`, holding the key row `token`, wraps onto `below`, a key
/// row's line: `token` is long and has no padding (padding ends a key), and
/// `below` is no longer than `line`, as a terminal's width holds both.
fn wraps(line: &str, token: &str, below: &str) -> bool {
    token.len() >= WRAPPED_ROW
        && !token.ends_with('=')
        && below.chars().count() <= line.chars().count()
}

/// Whether `line` holds nothing but a bar: the right border of a box wider
/// than the terminal, wrapped onto a line of its own.
fn border(line: &str) -> bool {
    let mut chars = line.trim().chars();
    chars
        .next()
        .is_some_and(|c| "\u{2502}\u{2503}\u{2551}|".contains(c))
        && chars.next().is_none()
}

/// The base64 a row holds once its gutter is off: `A-Za-z0-9+/`, then at most
/// two `=` (PEM pads the end only, and a key a terminal wraps can leave its
/// padding on a line alone), or `None`. The gutter is what a terminal
/// draws around a file's rows, a closed set so other text behind it stays:
/// spaces, a bar (`│`, `┃`, `║`, `|`) or `⎿` on either side, and a line number
/// followed by `→`, `:` or one of those (`cat -n`, `less -N`, `bat`, `grep -n`,
/// a file-read tool).
fn key_row(row: &str) -> Option<&str> {
    let gutter = |c: char| c.is_whitespace() || "\u{2502}\u{2503}\u{2551}|\u{23bf}".contains(c);
    let mut token = row.trim_matches(gutter);
    while let Some(rest) = token
        .strip_prefix(|c: char| c.is_ascii_digit())
        .map(|rest| rest.trim_start_matches(|c: char| c.is_ascii_digit()))
        .and_then(|rest| rest.strip_prefix(|c: char| c == '\u{2192}' || c == ':' || gutter(c)))
    {
        token = rest.trim_start_matches(gutter);
    }
    let data = token.trim_end_matches('=');
    let base64 = data
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"+/".contains(&byte));
    (base64 && !token.is_empty() && token.len() - data.len() <= 2).then_some(token)
}

/// API keys by prefix, each with the least number of token bytes after the
/// prefix that makes it a key and not a word (`sk-learn` stays).
fn prefixed_keys(text: &str) -> String {
    const PREFIXES: [(&str, usize); 7] = [
        ("github_pat_", 20),
        ("ghp_", 20),
        ("gho_", 20),
        ("ghu_", 20),
        ("ghs_", 20),
        ("ghr_", 20),
        ("sk-", 16),
    ];
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let boundary = at == 0 || !word_byte(bytes[at - 1]);
        if boundary {
            let length = PREFIXES.iter().find_map(|(prefix, least)| {
                let rest = bytes.get(at..)?.strip_prefix(prefix.as_bytes())?;
                let body = rest.iter().take_while(|byte| word_byte(**byte)).count();
                (body >= *least).then_some(prefix.len() + body)
            });
            // An AWS access key id: AKIA and 16 upper-case letters or digits.
            let aws = bytes.get(at..at + 20).is_some_and(|key| {
                key.starts_with(b"AKIA")
                    && key[4..]
                        .iter()
                        .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
                    && bytes.get(at + 20).is_none_or(|next| !word_byte(*next))
            });
            let elided = elided_sk_key_len(&bytes[at..]);
            if let Some(length) = elided.or(length).or(aws.then_some(20)) {
                out.extend_from_slice(REDACTED.as_bytes());
                at += length;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    text_of(out)
}

/// The length of an `sk-` key shown elided at the start of `bytes`: `sk-`,
/// then nothing or token bytes ending in `-` (`ant-`, `proj-`), `...` or
/// `…`, then at least 4 bytes of the key's tail (`sk-ant-...AbCd1234`).
/// Claude Code's API-key dialog prints a key so; the tail alone is still
/// part of the secret. The head must end in `-`, so a word such as
/// `sk-learn...done` stays. The tail is every printable, non-space ASCII
/// byte but a closing delimiter ([`elided_tail_byte`]): a custom key's tail
/// may hold `.`, `/`, `+` or `=`, and it still ends at a space, a quote or
/// a box border (`│`).
fn elided_sk_key_len(bytes: &[u8]) -> Option<usize> {
    let rest = bytes.strip_prefix(b"sk-")?;
    let head = rest.iter().take_while(|byte| word_byte(**byte)).count();
    if head != 0 && rest[head - 1] != b'-' {
        return None;
    }
    let after = &rest[head..];
    let dots = if after.starts_with(b"...") {
        3
    } else if after.starts_with("\u{2026}".as_bytes()) {
        "\u{2026}".len()
    } else {
        return None;
    };
    let tail = after[dots..]
        .iter()
        .take_while(|byte| elided_tail_byte(**byte))
        .count();
    (tail >= 4).then_some(3 + head + dots + tail)
}

/// A byte of an elided key's tail: printable, non-space ASCII that does not
/// close or enclose what holds the key (a quote, `,`, `;`, a closing
/// bracket, `>`).
fn elided_tail_byte(byte: u8) -> bool {
    byte.is_ascii_graphic() && !b"'\"`,;)]}>".contains(&byte)
}

/// `Bearer <token>`: the word stays, the token goes.
fn bearer(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let boundary = at == 0 || !word_byte(bytes[at - 1]);
        if boundary && starts_with_ignoring_case(bytes, at, "bearer") {
            let spaces = bytes[at + 6..]
                .iter()
                .take_while(|byte| **byte == b' ' || **byte == b'\t')
                .count();
            let start = at + 6 + spaces;
            let token = bytes[start..]
                .iter()
                .take_while(|byte| byte.is_ascii_alphanumeric() || b"-._~+/=_".contains(byte))
                .count();
            if spaces > 0 && token >= 8 {
                out.extend_from_slice(&bytes[at..start]);
                out.extend_from_slice(REDACTED.as_bytes());
                at = start + token;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    text_of(out)
}

/// The end of a value that runs to whitespace, a quote or a separator.
fn value_end(bytes: &[u8], start: usize, stops: &[u8]) -> usize {
    start
        + bytes[start..]
            .iter()
            .take_while(|byte| !byte.is_ascii_whitespace() && !stops.contains(byte))
            .count()
}

/// Is `name` (a header's, any case) one whose value is a credential?
fn credential_header(name: &[u8]) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_slice(),
        b"authorization" | b"proxy-authorization" | b"cookie"
    ) || [&b"-token"[..], b"-key", b"-secret", b"-password"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

/// A credential header, `Name: value` (or `=`), quoted or not: the name
/// stays, and so does an authorization's scheme word (`Basic`, `token`);
/// the value goes. A `Bearer` token is already gone ([`bearer`]).
fn headers(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let boundary = at == 0 || !word_byte(bytes[at - 1]);
        let name_len = bytes[at..]
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'-')
            .count();
        if boundary && name_len > 0 && credential_header(&bytes[at..at + name_len]) {
            let mut start = at + name_len;
            let skip = |start: &mut usize, set: &[u8]| {
                while bytes.get(*start).is_some_and(|byte| set.contains(byte)) {
                    *start += 1;
                }
            };
            skip(&mut start, b" \t\"'");
            // A header's colon is followed by a space or a quote; a colon
            // glued to its value is a URL's userinfo (`token:pass@`), which
            // [`userinfo`] reads.
            let separator = bytes.get(start).copied();
            let spaced = bytes
                .get(start + 1)
                .is_some_and(|byte| b" \t\"'".contains(byte));
            if separator == Some(b'=') || (separator == Some(b':') && spaced) {
                start += 1;
                skip(&mut start, b" \t\"'");
                // `Basic <credentials>`: the scheme stays. A scheme is a
                // word of letters followed by a space and more value.
                let word = bytes[start..]
                    .iter()
                    .take_while(|byte| byte.is_ascii_alphabetic())
                    .count();
                if word > 0
                    && bytes.get(start + word) == Some(&b' ')
                    && bytes
                        .get(start + word + 1)
                        .is_some_and(|byte| !byte.is_ascii_whitespace() && !b"\"'".contains(byte))
                {
                    start += word + 1;
                }
                let end = value_end(bytes, start, b"\"',;}");
                if end > start && &bytes[start..end] != REDACTED.as_bytes() {
                    out.extend_from_slice(&bytes[at..start]);
                    out.extend_from_slice(REDACTED.as_bytes());
                    at = end;
                    continue;
                }
            }
        }
        // Past the whole name: a header name never starts inside one.
        let step = name_len.max(1);
        out.extend_from_slice(&bytes[at..at + step]);
        at += step;
    }
    text_of(out)
}

/// `scheme://user:password@host`: the password goes, the user stays. A
/// password may hold `@` or `/`, so the userinfo runs to the last `@`
/// before the query or fragment; a `host:port/path@x` (digits up to the
/// first `/`) is a port, not a password.
fn userinfo(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at..].starts_with(b"://") {
            let start = at + 3;
            let end = start
                + bytes[start..]
                    .iter()
                    .take_while(|byte| !byte.is_ascii_whitespace() && !b"?#\"'<>`".contains(byte))
                    .count();
            let token = &bytes[start..end];
            if let Some(last_at) = token.iter().rposition(|byte| *byte == b'@')
                && let Some(colon) = token[..last_at].iter().position(|byte| *byte == b':')
                && !token[..colon].contains(&b'/')
                && colon + 1 < last_at
                && !is_port(&token[colon + 1..last_at])
                && &token[colon + 1..last_at] != REDACTED.as_bytes()
            {
                out.extend_from_slice(&bytes[at..=start + colon]);
                out.extend_from_slice(REDACTED.as_bytes());
                out.push(b'@');
                at = start + last_at + 1;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    text_of(out)
}

/// `8080/…`: digits up to the first `/` (or the end) read as a port.
fn is_port(after_colon: &[u8]) -> bool {
    let digits = after_colon
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    digits > 0 && after_colon.get(digits).is_none_or(|byte| *byte == b'/')
}

/// Does an assignment's or a key's `name` say its value is a credential?
fn secret_name(name: &[u8]) -> bool {
    // `PASSWORD` and `PASSWD` hold `PASS` (below).
    const ENDINGS: [&str; 6] = ["TOKEN", "SECRET", "KEY", "AUTH", "CREDENTIALS", "COOKIE"];
    const WITHIN: [&str; 2] = ["PASS", "PWD"];
    let upper = name.to_ascii_uppercase();
    ENDINGS.iter().any(|word| upper.ends_with(word.as_bytes()))
        || WITHIN.iter().any(|word| {
            upper
                .windows(word.len())
                .any(|window| window == word.as_bytes())
        })
}

/// `"token": "value"` in JSON: a string under a credential's key goes.
fn json_keys(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'"' {
            let name_len = bytes[at + 1..]
                .iter()
                .take_while(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(byte))
                .count();
            let close = at + 1 + name_len;
            if name_len > 0 && bytes.get(close) == Some(&b'"') && secret_name(&bytes[at + 1..close])
            {
                let mut start = close + 1;
                while bytes
                    .get(start)
                    .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
                {
                    start += 1;
                }
                if bytes.get(start) == Some(&b':') {
                    start += 1;
                    while bytes
                        .get(start)
                        .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
                    {
                        start += 1;
                    }
                    if bytes.get(start) == Some(&b'"') {
                        let value = start + 1;
                        let mut end = value;
                        while end < bytes.len() && bytes[end] != b'"' {
                            end += usize::from(bytes[end] == b'\\') + 1;
                        }
                        let end = end.min(bytes.len());
                        if end > value && &bytes[value..end] != REDACTED.as_bytes() {
                            out.extend_from_slice(&bytes[at..value]);
                            out.extend_from_slice(REDACTED.as_bytes());
                            at = end;
                            continue;
                        }
                    }
                }
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    text_of(out)
}

/// The token starting at `start`: up to whitespace or a closing quote.
fn token_end(bytes: &[u8], start: usize) -> usize {
    value_end(bytes, start, b"\"';&|")
}

/// Credential flags on a command line: `-u`/`--user user:pass` (the user
/// stays), `--password v`, `sshpass -p v`, and `-pv` on a line that runs
/// `mysql` or `mariadb` (there `-p` glued to a value is the password).
fn flags(text: &str) -> String {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    let mut line_start = 0;
    while at < bytes.len() {
        if bytes[at] == b'\n' {
            line_start = at + 1;
        }
        let boundary = at == 0 || bytes[at - 1].is_ascii_whitespace();
        if boundary && bytes[at] == b'-' {
            let flag_len = bytes[at..]
                .iter()
                .take_while(|byte| !byte.is_ascii_whitespace() && **byte != b'=')
                .count();
            let flag = &bytes[at..at + flag_len];
            let line = &lower[line_start..at];
            let next = |from: usize| -> Option<(usize, usize)> {
                let gap = bytes[from..]
                    .iter()
                    .take_while(|byte| **byte == b' ' || **byte == b'=')
                    .count();
                let start = from + gap;
                let start =
                    start + usize::from(bytes.get(start).is_some_and(|byte| b"\"'".contains(byte)));
                let end = token_end(bytes, start);
                (gap > 0 && end > start).then_some((start, end))
            };
            // The span of the value to replace, if this flag carries one.
            let secret: Option<(usize, usize)> = match flag {
                b"-u" | b"--user" => next(at + flag_len).and_then(|(start, end)| {
                    let colon = bytes[start..end].iter().position(|byte| *byte == b':')?;
                    (start + colon + 1 < end).then_some((start + colon + 1, end))
                }),
                b"--password" | b"--passwd" => next(at + flag_len),
                b"-p" if line.trim_end().ends_with("sshpass") => next(at + flag_len),
                _ if flag.len() > 2
                    && flag.starts_with(b"-p")
                    && !flag.starts_with(b"--")
                    && (line.contains("mysql") || line.contains("mariadb")) =>
                {
                    Some((at + 2, at + flag_len))
                }
                _ => None,
            };
            if let Some((start, end)) = secret
                && &bytes[start..end] != REDACTED.as_bytes()
            {
                out.extend_from_slice(&bytes[at..start]);
                out.extend_from_slice(REDACTED.as_bytes());
                at = end;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    text_of(out)
}

/// `NAME=value` where the name ends in a secret's word: the value goes.
fn assignments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'=' {
            let name_start = bytes[..at]
                .iter()
                .rposition(|byte| !(byte.is_ascii_alphanumeric() || *byte == b'_'))
                .map_or(0, |before| before + 1);
            let name = &bytes[name_start..at];
            if !name.is_empty() && secret_name(name) {
                let quote = bytes
                    .get(at + 1)
                    .copied()
                    .filter(|byte| *byte == b'"' || *byte == b'\'');
                let start = at + 1 + usize::from(quote.is_some());
                let end = match quote {
                    Some(quote) => {
                        start
                            + bytes[start..]
                                .iter()
                                .take_while(|byte| **byte != quote)
                                .count()
                    }
                    None => value_end(bytes, start, b"\"',;&"),
                };
                if end > start && &bytes[start..end] != REDACTED.as_bytes() {
                    out.extend_from_slice(&bytes[at..start]);
                    out.extend_from_slice(REDACTED.as_bytes());
                    at = end;
                    continue;
                }
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    text_of(out)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::{REDACTED, private_keys, redact, redact_event};
    use crate::event::EventKind;
    use sha2::{Digest, Sha256};
    use std::collections::HashSet;

    #[test]
    fn api_keys_go_by_their_prefix() {
        assert_eq!(
            redact("auth failed for sk-ant-api03-AbCdEf0123456789xyz, retry"),
            format!("auth failed for {REDACTED}, retry")
        );
        assert_eq!(
            redact("token ghp_0123456789abcdefABCDEF0123 rejected"),
            format!("token {REDACTED} rejected")
        );
        assert_eq!(
            redact("github_pat_11ABCDEFG0123456789_abcdefghijklmnop"),
            REDACTED
        );
        assert_eq!(
            redact("key AKIAIOSFODNN7EXAMPLE used"),
            format!("key {REDACTED} used")
        );
        // Words that merely start the same way stay.
        assert_eq!(redact("pip install sk-learn"), "pip install sk-learn");
        assert_eq!(redact("risk-...done"), "risk-...done");
        assert_eq!(redact("sk-... and more"), "sk-... and more");
        assert_eq!(redact("sk-learn...done"), "sk-learn...done");
        assert_eq!(
            redact("use sk-learn\u{2026}done here"),
            "use sk-learn\u{2026}done here"
        );
        assert_eq!(redact("risk-assessment"), "risk-assessment");
        assert_eq!(redact("AKIAX is short"), "AKIAX is short");
    }

    #[test]
    fn an_elided_sk_key_as_claude_s_api_key_dialog_shows_it_goes() {
        assert_eq!(
            redact("ANTHROPIC_API_KEY: sk-ant-...Zq9xW3vT0aBcDeFgHiJk"),
            format!("ANTHROPIC_API_KEY: {REDACTED}")
        );
        assert_eq!(
            redact("key sk-ant-\u{2026}Zq9x used"),
            format!("key {REDACTED} used")
        );
        assert_eq!(redact("sk-...Zq9xW3"), REDACTED);
        let once = redact("│ ANTHROPIC_API_KEY: sk-ant-...Zq9xW3vT0aBcDeFgHiJk │");
        assert_eq!(redact(&once), once);
        assert!(!once.contains("Zq9x"));
        assert!(once.ends_with(" \u{2502}"));
        assert_eq!(
            redact("key sk-proj-...Zq9xW3 used"),
            format!("key {REDACTED} used")
        );
    }

    #[test]
    fn an_elided_sk_key_whose_tail_holds_non_token_bytes_goes_whole() {
        for tail in [
            "ab.cdefghijklmnopqr",
            "abcd/efgh+ijkl=",
            "x.y/z+w=",
            "a_b-c.d",
        ] {
            let text = format!("ANTHROPIC_API_KEY: sk-ant-...{tail} set");
            assert_eq!(
                redact(&text),
                format!("ANTHROPIC_API_KEY: {REDACTED} set"),
                "{tail}"
            );
        }
        // The tail stops at a quote, a closing delimiter or a box border.
        assert_eq!(
            redact("key='sk-...ab.cd/ef', next"),
            format!("key='{REDACTED}', next")
        );
        assert_eq!(redact("(sk-...abcd=)"), format!("({REDACTED})"));
        assert_eq!(
            redact("\u{2502}sk-ant-...ab+cd\u{2502}"),
            format!("\u{2502}{REDACTED}\u{2502}")
        );
        // Still at least 4 bytes of tail.
        assert_eq!(redact("sk-...a.b"), "sk-...a.b");
    }

    #[test]
    fn bearer_tokens_and_api_key_headers_lose_their_values() {
        assert_eq!(
            redact("curl -H 'Authorization: Bearer eyJhbGciOi.J9x-y_z' https://api"),
            format!("curl -H 'Authorization: Bearer {REDACTED}' https://api")
        );
        assert_eq!(
            redact("x-api-key: abcdef0123456789"),
            format!("x-api-key: {REDACTED}")
        );
        assert_eq!(
            redact(r#"{"X-Api-Key": "abc123def"}"#),
            format!(r#"{{"X-Api-Key": "{REDACTED}"}}"#)
        );
        // Prose about bearers keeps its words.
        assert_eq!(redact("the bearer of bad news"), "the bearer of bad news");
    }

    #[test]
    fn a_urls_password_goes_and_its_user_stays() {
        assert_eq!(
            redact("connect postgres://spawn:hunter2@127.0.0.1:5432/spawn failed"),
            format!("connect postgres://spawn:{REDACTED}@127.0.0.1:5432/spawn failed")
        );
        assert_eq!(
            redact("https://x-access-token:abc@github.com/o/r.git"),
            format!("https://x-access-token:{REDACTED}@github.com/o/r.git")
        );
        // No password, or no userinfo: nothing to redact.
        assert_eq!(
            redact("git@github.com:o/r.git and https://user@host/x"),
            "git@github.com:o/r.git and https://user@host/x"
        );
        assert_eq!(
            redact("http://127.0.0.1:8791/v1"),
            "http://127.0.0.1:8791/v1"
        );
    }

    #[test]
    fn secret_assignments_lose_their_values() {
        assert_eq!(
            redact("PGPASSWORD=s3cret psql"),
            format!("PGPASSWORD={REDACTED} psql")
        );
        assert_eq!(
            redact("export GITHUB_TOKEN=\"abc def\"; next"),
            format!("export GITHUB_TOKEN=\"{REDACTED}\"; next")
        );
        assert_eq!(
            redact("--api_key=xyz --client-secret=q"),
            format!("--api_key={REDACTED} --client-secret={REDACTED}")
        );
        assert_eq!(
            redact("GET /cb?token=abc&page=2"),
            format!("GET /cb?token={REDACTED}&page=2")
        );
        assert_eq!(
            redact("AWS_SECRET_ACCESS_KEY=wJal"),
            format!("AWS_SECRET_ACCESS_KEY={REDACTED}")
        );
        // Other assignments, and empty values, stay.
        assert_eq!(redact("PATH=/bin a==b KEY= x"), "PATH=/bin a==b KEY= x");
    }

    #[test]
    fn text_without_credentials_comes_back_unchanged() {
        for text in [
            "",
            "error: exit 1",
            "命令失败：没有这个文件",
            "❯ ready · 249 tok/s",
            "see https://docs.rs/serde and a@b.c",
        ] {
            assert_eq!(redact(text), text);
        }
        // Redacting twice changes nothing more.
        let once = redact("PASSWORD=x Bearer abcdefghijk sk-0123456789abcdefgh");
        assert_eq!(redact(&once), once);
    }

    #[test]
    fn an_event_loses_the_credentials_in_its_free_text() {
        let mut failed = EventKind::ToolFailed {
            tool_use_id: "toolu_sk-0123456789abcdefgh".to_string(),
            error: "curl: Bearer abcdefghijkl denied".to_string(),
        };
        redact_event(&mut failed);
        assert_eq!(
            failed,
            EventKind::ToolFailed {
                tool_use_id: "toolu_sk-0123456789abcdefgh".to_string(),
                error: format!("curl: Bearer {REDACTED} denied"),
            },
            "the error is redacted, the identifier is not"
        );
        let mut finished = EventKind::CommandFinished {
            command_id: crate::id::CommandId(1),
            succeeded: false,
            error: Some("push https://u:p4ss@host/r.git refused".to_string()),
        };
        redact_event(&mut finished);
        assert!(matches!(
            finished,
            EventKind::CommandFinished { error: Some(error), .. } if !error.contains("p4ss")
        ));
    }

    /// The shapes rev-e's probe found reaching a stored tool summary
    /// (review-ui-ia-tools.md), each with its own assertion so a pass that
    /// loses one fails here.
    #[test]
    fn credential_headers_lose_their_values_whatever_the_scheme() {
        let r = REDACTED;
        assert_eq!(
            redact("curl -H 'Authorization: Basic YWxpY2U6aHVudGVyMg==' https://x"),
            format!("curl -H 'Authorization: Basic {r}' https://x")
        );
        assert_eq!(
            redact("curl -H \"Authorization: s3cr3tR4wT0k3n\" https://x"),
            format!("curl -H \"Authorization: {r}\" https://x")
        );
        assert_eq!(
            redact("curl -H 'Authorization: token 0123456789abcdef0123' https://x"),
            format!("curl -H 'Authorization: token {r}' https://x")
        );
        assert_eq!(
            redact("Proxy-Authorization: Basic dTpw"),
            format!("Proxy-Authorization: Basic {r}")
        );
        assert_eq!(
            redact("curl -H 'PRIVATE-TOKEN: glpat-AbCdEf0123456789' https://x"),
            format!("curl -H 'PRIVATE-TOKEN: {r}' https://x")
        );
        assert_eq!(
            redact("curl -H 'X-Auth-Token: abcd1234efgh5678' https://x"),
            format!("curl -H 'X-Auth-Token: {r}' https://x")
        );
        assert_eq!(redact("Cookie: sid=abc123"), format!("Cookie: {r}"));
        assert_eq!(
            redact("X-Client-Secret: q1w2e3"),
            format!("X-Client-Secret: {r}")
        );
        assert_eq!(
            redact("X-Db-Password: q1w2e3"),
            format!("X-Db-Password: {r}")
        );
        // A header name in prose, a colon glued to a URL's userinfo, and
        // other headers stay.
        assert_eq!(
            redact("Authorization failed: check it"),
            "Authorization failed: check it"
        );
        assert_eq!(
            redact("Content-Type: application/json"),
            "Content-Type: application/json"
        );
        assert_eq!(redact("author: Ann"), "author: Ann");
    }

    #[test]
    fn credential_flags_lose_their_values() {
        let r = REDACTED;
        assert_eq!(
            redact("curl -u alice:hunter2pass https://api.example/v1"),
            format!("curl -u alice:{r} https://api.example/v1")
        );
        assert_eq!(
            redact("curl --user alice:hunter2pass https://x"),
            format!("curl --user alice:{r} https://x")
        );
        assert_eq!(
            redact("mysql --password hunter2pass -u root"),
            format!("mysql --password {r} -u root")
        );
        assert_eq!(
            redact("mysql -phunter2pass -u root"),
            format!("mysql -p{r} -u root")
        );
        assert_eq!(
            redact("mariadb -uroot -phunter2pass db"),
            format!("mariadb -uroot -p{r} db")
        );
        assert_eq!(
            redact("sshpass -p hunter2pass ssh host"),
            format!("sshpass -p {r} ssh host")
        );
        // The same flags meaning something else stay: a user without a
        // password, a port, a path, a parent directory.
        for text in [
            "curl -u alice https://x",
            "ssh -p 2222 host",
            "mkdir -p crates/x",
            "cargo test -p spawn-cli",
            "git log -p -3",
            "ps -u ckl",
        ] {
            assert_eq!(redact(text), text);
        }
    }

    #[test]
    fn pass_and_pwd_names_and_json_keys_lose_their_values() {
        let r = REDACTED;
        assert_eq!(
            redact("DB_PASS=hunter2pass ./run"),
            format!("DB_PASS={r} ./run")
        );
        assert_eq!(
            redact("PGPWD=hunter2pass ./run"),
            format!("PGPWD={r} ./run")
        );
        assert_eq!(
            redact("SMTP_PASSPHRASE=x ./run"),
            format!("SMTP_PASSPHRASE={r} ./run")
        );
        assert_eq!(redact("GH_AUTH=abc ./run"), format!("GH_AUTH={r} ./run"));
        assert_eq!(
            redact("GCP_CREDENTIALS=abc ./run"),
            format!("GCP_CREDENTIALS={r} ./run")
        );
        assert_eq!(
            redact("SESSION_COOKIE=abc ./run"),
            format!("SESSION_COOKIE={r} ./run")
        );
        assert_eq!(
            redact("curl -d '{\"token\": \"abcdef123456\"}' https://x"),
            format!("curl -d '{{\"token\": \"{r}\"}}' https://x")
        );
        assert_eq!(
            redact(r#"{"password":"p\"w","user":"u"}"#),
            format!(r#"{{"password":"{r}","user":"u"}}"#)
        );
        assert_eq!(
            redact(r#"{"api_key": "k1", "client_secret": "s1"}"#),
            format!(r#"{{"api_key": "{r}", "client_secret": "{r}"}}"#)
        );
        // Other keys and names stay.
        assert_eq!(
            redact(r#"{"tokens": 3, "user": "u", "path": "/x"}"#),
            r#"{"tokens": 3, "user": "u", "path": "/x"}"#
        );
        assert_eq!(redact("RUST_LOG=debug ./run"), "RUST_LOG=debug ./run");
    }

    #[test]
    fn a_urls_password_holding_an_at_or_a_slash_goes_whole() {
        let r = REDACTED;
        assert_eq!(
            redact("psql postgres://spawn:hun@ter2pass@db/spawn"),
            format!("psql postgres://spawn:{r}@db/spawn")
        );
        assert_eq!(
            redact("psql postgres://spawn:hun/ter2pass@db/spawn"),
            format!("psql postgres://spawn:{r}@db/spawn")
        );
        assert_eq!(
            redact("DATABASE_URL=postgres://spawn:hunter2pass@db/spawn ./run"),
            format!("DATABASE_URL=postgres://spawn:{r}@db/spawn ./run")
        );
        // A port, then an `@` in the path, is not a password.
        assert_eq!(
            redact("https://example.com:8080/a@b/c"),
            "https://example.com:8080/a@b/c"
        );
        assert_eq!(
            redact("https://example.com/a:b@c"),
            "https://example.com/a:b@c"
        );
    }

    #[test]
    fn a_redacted_summary_is_no_longer_whole() {
        let started = |summary: &str| EventKind::ToolStarted {
            tool_name: "Bash".to_string(),
            tool_use_id: "a".to_string(),
            summary: Some(summary.to_string()),
            summary_whole: true,
        };
        let mut secret = started("PGPASSWORD=s3cret psql");
        redact_event(&mut secret);
        assert_eq!(
            secret,
            EventKind::ToolStarted {
                tool_name: "Bash".to_string(),
                tool_use_id: "a".to_string(),
                summary: Some(format!("PGPASSWORD={REDACTED} psql")),
                summary_whole: false,
            }
        );
        let mut plain = started("git status");
        redact_event(&mut plain);
        assert_eq!(
            plain,
            started("git status"),
            "nothing to redact: still whole"
        );
    }

    #[test]
    fn agent_observed_and_queue_updated_redact_secrets() {
        let mut observed = EventKind::AgentObserved {
            terminal_address: "t1".to_string(),
            managed_session_id: None,
            engine: Some("claude".to_string()),
            native_session_id: None,
            fidelity: "screen_only".to_string(),
            origins: vec!["herdr_pty".to_string()],
            event_kind: "error_observed".to_string(),
            summary: Some("key sk-ant-secret1234567890abcdef failed".to_string()),
            observed_at_ms: Some(1),
            metadata: serde_json::json!({
                "token": "ghp_0123456789abcdefghij012345",
                "note": "AKIAIOSFODNN7EXAMPLE"
            }),
        };
        redact_event(&mut observed);
        let wire = serde_json::to_string(&observed).expect("serialize");
        assert!(!wire.contains("sk-ant-secret"));
        assert!(!wire.contains("ghp_012345"));
        assert!(!wire.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(wire.contains(REDACTED));

        let mut queued = EventKind::AgentQueueUpdated {
            terminal_address: "t1".to_string(),
            managed_session_id: None,
            queue_id: 7,
            action: "failed".to_string(),
            mode: "steer".to_string(),
            status: "failed".to_string(),
            principal: "human".to_string(),
            summary: Some("Authorization: Bearer supersecret_token_999".to_string()),
            error: Some("curl PGPASSWORD=topsecret failed".to_string()),
        };
        redact_event(&mut queued);
        let qwire = serde_json::to_string(&queued).expect("serialize");
        assert!(!qwire.contains("supersecret_token_999"));
        assert!(!qwire.contains("topsecret"));
        assert!(qwire.contains(REDACTED));
    }

    // Each key type, with a real key's size in bytes and row width (64 in a
    // PEM file, 70 in an OpenSSH key).
    const KEYS: [(&str, usize, usize); 7] = [
        ("OPENSSH PRIVATE KEY", 401, 70),
        ("RSA PRIVATE KEY", 1192, 64),
        ("EC PRIVATE KEY", 121, 64),
        ("DSA PRIVATE KEY", 444, 64),
        ("ENCRYPTED PRIVATE KEY", 1298, 64),
        ("PRIVATE KEY", 138, 64),
        ("PGP PRIVATE KEY BLOCK", 400, 64),
    ];

    /// A gutter a terminal draws around screen line `row`, numbered `n`;
    /// `first` marks a view's first line.
    type Gutter = fn(bool, usize, &str) -> String;

    /// The gutters of spawn-node#27, each named, and one numbered twice.
    const GUTTERS: [(&str, Gutter); 21] = [
        ("spaces", |_, _, row| format!("    {row}")),
        ("nbsp", |_, _, row| format!("\u{a0}\u{a0}{row}")),
        ("crlf", |_, _, row| format!("{row}\r")),
        ("box-gutter", |_, _, row| format!("│ {row}")),
        ("box-closed", |_, _, row| format!("│ {row:<40} │")),
        ("heavy-box", |_, _, row| format!("┃ {row} ┃")),
        ("double-box", |_, _, row| format!("║ {row} ║")),
        ("ascii-box", |_, _, row| format!("| {row} |")),
        ("line-number", |_, n, row| format!("{n:6}→{row}")),
        ("cat-n-tab", |_, n, row| format!("{n:6}\t{row}")),
        ("cat-n-screen", |_, n, row| format!("{n:6}  {row}")),
        ("bat", |_, n, row| format!("{n:4} │ {row}")),
        ("grep-n", |_, n, row| format!("{n}:{row}")),
        // `cat -n`'s tab after a number ending at column 7 is one space.
        ("cat-n-wide-number", |_, n, row| {
            format!("{} {row}", 1_000_000 + n)
        }),
        ("cat-n-in-bar", |_, n, row| format!("|{n:6} {row} |")),
        ("less-N", |_, n, row| format!("{n:7} {row}")),
        ("number-bar", |_, n, row| format!("{n:4}│{row}")),
        ("hook-on-first-line", |first, _, row| {
            format!("{}{row}", if first { "  ⎿  " } else { "     " })
        }),
        ("hook-and-number", |first, n, row| {
            format!("{}{n:6}→{row}", if first { "  ⎿  " } else { "     " })
        }),
        ("box-and-number", |_, n, row| format!("│ {n:4}→{row:<40} │")),
        // A file-read tool's view of a `cat -n` dump.
        ("numbered-twice", |_, n, row| format!("{n:6}→{n:6}\t{row}")),
    ];

    fn markers(label: &str) -> (String, String) {
        (
            format!("-----BEGIN {label}-----"),
            format!("-----END {label}-----"),
        )
    }

    /// `lines` as a screen shows them behind `gutter`, numbered from `n`.
    fn screen(gutter: Gutter, n: usize, lines: &[&str]) -> Vec<String> {
        lines
            .iter()
            .enumerate()
            .map(|(i, line)| gutter(i == 0, n + i, line))
            .collect()
    }

    /// A fake key's base64 rows, no real key: `bytes` bytes' worth of base64
    /// characters drawn from SHA-256 of a counter, in rows of `width`, the
    /// last one short and padded as an encoder leaves it.
    fn fake_rows(bytes: usize, width: usize) -> Vec<String> {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let padding = (3 - bytes % 3) % 3;
        let mut body: String = (0_u32..)
            .flat_map(|counter| Sha256::digest(counter.to_le_bytes()).to_vec())
            .take(bytes.div_ceil(3) * 4 - padding)
            .map(|byte| char::from(ALPHABET[usize::from(byte % 64)]))
            .collect();
        body.push_str(&"=".repeat(padding));
        body.as_bytes()
            .chunks(width)
            .map(|row| String::from_utf8_lossy(row).into_owned())
            .collect()
    }

    /// The texts a store keeps of `lines` read in parts, each redacted on
    /// its own: BEGIN alone, END alone (BEGIN scrolled off), two reads cut at
    /// each line and their join redacted again (as a node's log is), and
    /// three reads around each middle line.
    fn stored_reads(gutter: Gutter, lines: &[&str]) -> Vec<String> {
        let last = lines.len() - 1;
        let shown = screen(gutter, 98, lines);
        let mut stored = vec![
            redact(&shown[..last].join("\n")),
            redact(&screen(gutter, 99, &lines[1..]).join("\n")),
        ];
        for cut in 1..lines.len() {
            let head = redact(&shown[..cut].join("\n"));
            let tail = redact(&shown[cut..].join("\n"));
            stored.push(redact(&format!("{head}\n{tail}")));
            stored.extend([head, tail]);
        }
        stored.extend(shown[1..last].iter().map(|line| redact(line)));
        stored
    }

    #[test]
    fn a_whole_pem_private_key_goes_whatever_its_type_or_gutter() {
        for (label, bytes, width) in KEYS {
            let (begin, end) = markers(label);
            let rows = fake_rows(bytes, width);
            let mut lines = vec!["$ cat key", begin.as_str()];
            lines.extend(rows.iter().map(String::as_str));
            lines.extend([&end[..], "$ ls"]);
            for (name, gutter) in GUTTERS {
                let shown = screen(gutter, 98, &lines).join("\n");
                let start = shown.find(&begin).expect("a BEGIN line");
                let stop = shown.find(&end).expect("an END line") + end.len();
                let whole = format!("{}{REDACTED}{}", &shown[..start], &shown[stop..]);
                assert_eq!(redact(&shown), whole, "{label} behind {name}");
            }
        }
        // A legacy encrypted key's headers and the blank line after them.
        let (begin, end) = markers("RSA PRIVATE KEY");
        let headers =
            "Proc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0123456789ABCDEF0123456789ABCDEF";
        let rows = fake_rows(97, 64).join("\n");
        let shown = format!("$ cat key\n{begin}\n{headers}\n\n{rows}\n{end}\n$ ls");
        assert_eq!(redact(&shown), format!("$ cat key\n{REDACTED}\n$ ls"));
        // A certificate before the key, as a server's bundle holds them: its
        // markers are no key's and stay.
        let certificate = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----";
        let bundle = format!("{certificate}\n{begin}\n{rows}\n{end}");
        assert_eq!(redact(&bundle), format!("{certificate}\n{REDACTED}"));
        // A BEGIN reaches to the first END after it, another BEGIN between.
        let two = format!("{begin}\n{rows}\n$ cat b.pem\n{begin}\n{rows}\n{end}\n$ ls");
        assert_eq!(redact(&two), format!("{REDACTED}\n$ ls"));
    }

    #[test]
    fn a_key_read_in_parts_leaves_no_row_in_any_read() {
        for (label, bytes, width) in KEYS {
            let (begin, end) = markers(label);
            let rows = fake_rows(bytes, width);
            let mut lines = vec![&begin[..]];
            lines.extend(rows.iter().map(String::as_str));
            lines.push(&end);
            for (name, gutter) in GUTTERS {
                // The key's last row is short: a middle read holding it
                // alone has no marker and no full row, so it is left out.
                let mut stored = stored_reads(gutter, &lines);
                stored.remove(stored.len() - 1);
                for text in stored {
                    for row in &rows {
                        assert!(
                            !text.contains(row.as_str()),
                            "{label} behind {name}: {text:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rows_of_one_case_go_with_the_marker_beside_them() {
        // One case on purpose: with no marker a row needs both cases, so only
        // the rule for rows beside a marker can take these.
        let body = [
            "AAAA+FAKE/FAKEFAKEFAKEFAKEFAKEFAKE0001",
            "AAAA+FAKE/FAKEFAKEFAKEFAKEFAKEFAKE0002",
            "AAAA+FAKE/FAKEFAKEFAKEFAKEFAKEFAKE0003",
            "AAAA+FAKE/FAKEFAKEFAKEFAKEFAKEFAKE0004",
        ];
        for (label, _, _) in KEYS {
            let (begin, end) = markers(label);
            let mut lines = vec![&begin[..]];
            lines.extend(body);
            lines.push(&end);
            for (name, gutter) in GUTTERS {
                // A middle read without a marker keeps rows of one case.
                let middles = lines.len() - 2;
                let mut stored = stored_reads(gutter, &lines);
                stored.truncate(stored.len() - middles);
                for text in stored {
                    assert!(!text.contains("FAKE"), "{label} behind {name}: {text:?}");
                }
            }
        }
    }

    #[test]
    fn beside_a_marker_a_key_row_has_eight_characters_and_its_last_row_two() {
        let r = REDACTED;
        let (begin, end) = markers("RSA PRIVATE KEY");
        // Two 12-character rows and the short last row.
        let rows = "MIIBOg+BAA/B\nAKj34GkxFhD9\nQQ==";
        for (text, stored) in [
            (format!("{begin}\n{rows}\nDone"), format!("{r}\nDone")),
            (format!("Done\n{rows}\n{end}"), format!("Done\n{r}")),
            // A 1-character row, and three `=`, are not base64 rows.
            (format!("11axQb4\nQ\n{end}"), format!("11axQb4\nQ\n{r}")),
            (
                format!("{begin}\nAAAA====\nDone"),
                format!("{r}\nAAAA====\nDone"),
            ),
            // Inner rows need 8 characters: 8 is taken, 7 stops the scan.
            (
                format!("{begin}\nAKj34Gkx\nMIIBOg+B\nQQ==\nDone"),
                format!("{r}\nDone"),
            ),
            (
                format!("Done\nAKj34Gkx\nMIIBOg+B\nQQ==\n{end}"),
                format!("Done\n{r}"),
            ),
            (
                format!("Done\nAKj34Gk\nMIIBOg+B\nQQ==\n{end}"),
                format!("Done\nAKj34Gk\n{r}"),
            ),
            // A number, one space and a short word beside a lone marker has
            // the shape of a `less -N` key's short last row, so it goes; with
            // no marker it stays (below).
            (format!("      7 passed\n{end}"), r.to_string()),
            (
                format!("{begin}\n      7 passed\nDone"),
                format!("{r}\nDone"),
            ),
        ] {
            assert_eq!(redact(&text), stored);
        }
        // Go's `pem.EncodeToMemory` of 97 bytes: rows of 64, 64 and 4, here
        // behind a file-read tool's line numbers.
        let rows = ["U1NT".repeat(16), "QUFB".repeat(16), "QQ==".to_string()];
        let lines = [&begin, &rows[0], &rows[1], &rows[2], &end];
        let lines: Vec<String> = lines
            .iter()
            .enumerate()
            .map(|(i, line)| format!("{:6}→{line}", i + 1))
            .collect();
        for text in [lines[..4].join("\n"), lines[1..].join("\n")] {
            let stored = redact(&text);
            assert!(
                rows.iter().all(|row| !stored.contains(row.as_str())),
                "{stored:?}"
            );
        }
    }

    #[test]
    fn text_that_is_no_key_stays_beside_a_lone_marker() {
        let (begin, end) = markers("RSA PRIVATE KEY");
        for line in [
            // `=` is base64 padding only at the end.
            "│ BuildMode=Debug │",
            "│ ===== │",
            // Go and Rust listings: cat -n raw and on screen, grep -n, a
            // file-read tool and bat.
            "     3\tfunc isKey(line string) bool {",
            "     4          return strings.HasPrefix(line, header)",
            "12:func isKey(line string) bool {",
            "    40→fn redact(text: &str) -> String {",
            "  41 │     let text = private_keys(text);",
            // Tables, prose, a URL, a tool summary and status lines.
            "│ file        │ purpose      │",
            "| name | value |",
            "    12→ hello world, this is prose",
            "    12 hello world, this is prose",
            "https://example.com/keys/id_ed25519.pub",
            "  ⎿  Read 40 lines",
            "      7 passed, 0 failed",
            "• Explored",
        ] {
            assert_eq!(
                redact(&format!("{begin}\n{line}")),
                format!("{REDACTED}\n{line}")
            );
            assert_eq!(
                redact(&format!("{line}\n{end}")),
                format!("{line}\n{REDACTED}")
            );
        }
    }

    #[test]
    fn with_no_marker_only_a_long_base64_row_of_both_cases_goes() {
        let sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        for (row, goes) in [
            ("1f9e0c2b7a4d5e6f8091a2b3c4d5e6f708192a3b".to_string(), false), // a git SHA
            (sha256.to_string(), false),
            (sha256.to_uppercase(), false),
            ("n4bQgYhMfWWaL+qgxVrQFaO/TxsrC4Is0V1sFbDwCgg=".to_string(), false), // base64 SHA-256
            (format!("{}Ab1", "Ab+/".repeat(14)), false), // 59 characters
            ("12 apples".to_string(), false),
            ("      7 passed".to_string(), false),
            (format!("commit {sha256} fixes it"), false),
            ("let x = handleTerminalScreenDeltaRedactionForSplitPrivateKeyBodyRows();".to_string(), false),
            ("Ab+/".repeat(15), true), // 60 characters
            (format!("{}Ab==", "Ab+/".repeat(14)), true), // 60, padding included
            // A base64 SHA-512 is 88 characters of both cases, and so is a
            // long camelCase name alone on its row: both go.
            ("7iaw3Ur350mqGo7jwQrpkj9hiYB3Lkc/iBml1JQODbJ6wYX4oOHV+E+IvIh/1nsUNzLDBMxfqa2Ob1f1ACio/w==".to_string(), true),
            ("handleTerminalScreenDeltaRedactionForSplitPrivateKeyBodyRows".to_string(), true),
            (format!("│ {} │", "Rk9V".repeat(16)), true),
        ] {
            // The row first, in the middle, and last with no newline after
            // it, between lines that hold no key row.
            for text in [format!("{row}\n$ ls"), format!("$ cat a\n{row}\n$ ls"), format!("$ cat a\n{row}")] {
                let stored = if goes { text.replacen(&row, REDACTED, 1) } else { text.clone() };
                assert_eq!(redact(&text), stored);
            }
        }
    }

    #[test]
    fn a_text_without_a_key_comes_back_borrowed() {
        // Read in place: no copy of a log without a key row, however long.
        let text = format!(
            "{}{}{}",
            "\n".repeat(4096),
            "ok\n".repeat(4096),
            "a lower-case row long enough to pass the length check, and more\n".repeat(64)
        );
        assert!(matches!(private_keys(&text), Cow::Borrowed(_)));
    }

    #[test]
    fn a_key_on_screen_is_stored_as_one_redaction_in_place() {
        let (begin, end) = markers("OPENSSH PRIVATE KEY");
        let rows = fake_rows(401, 70);
        let shown = format!(
            "$ cat ~/.ssh/id_ed25519\n{begin}\n{}\n{end}\n$ ",
            rows.join("\n")
        );
        assert_eq!(
            redact(&shown),
            format!("$ cat ~/.ssh/id_ed25519\n{REDACTED}\n$ ")
        );
        // A file-read tool's view of it, read in two parts.
        let mut lines = vec![begin];
        lines.extend(rows);
        lines.push(end);
        let lines: Vec<String> = lines
            .iter()
            .enumerate()
            .map(|(i, line)| format!("{:6}→{line}", i + 1))
            .collect();
        assert_eq!(redact(&lines[..4].join("\n")), format!("     1→{REDACTED}"));
        assert_eq!(
            redact(&format!("{}\n    11→", lines[4..].join("\n"))),
            format!("{REDACTED}\n    11→")
        );
    }

    /// `lines` as a terminal `cols` wide shows them: each cut into lines of
    /// `cols` characters, as it wraps a line too long for it. With each line,
    /// the part it holds of the key row `rows[i]` shown on `lines[i]`, and `i`.
    fn wrapped(
        lines: &[String],
        rows: &[Option<&str>],
        cols: usize,
    ) -> Vec<(String, String, usize)> {
        let mut shown = Vec::new();
        for (source, (line, row)) in lines.iter().zip(rows).enumerate() {
            let chars: Vec<char> = line.chars().collect();
            let key = row.map_or((0, 0), |row| {
                let start = line[..line.find(row).expect("the row")].chars().count();
                (start, start + row.len())
            });
            for (index, part) in chars.chunks(cols).enumerate() {
                let (from, to) = (index * cols, index * cols + part.len());
                let held = &chars[from.max(key.0).min(to)..to.min(key.1).max(from)];
                shown.push((part.iter().collect(), held.iter().collect(), source));
            }
        }
        shown
    }

    #[test]
    fn a_key_wrapped_by_a_narrow_terminal_leaves_no_line_in_any_read() {
        for cols in [58, 80] {
            for (label, bytes, width) in KEYS {
                let (begin, end) = markers(label);
                let rows = fake_rows(bytes, width);
                let mut lines = vec![&begin[..]];
                lines.extend(rows.iter().map(String::as_str));
                lines.push(&end);
                let mut keys = vec![None];
                keys.extend(rows.iter().map(|row| Some(row.as_str())));
                keys.push(None);
                for (name, gutter) in GUTTERS {
                    let shown = wrapped(&screen(gutter, 98, &lines), &keys, cols);
                    let text: Vec<&str> = shown.iter().map(|(line, ..)| line.as_str()).collect();
                    let last = text.len() - 1;
                    assert!(text[0].contains(&begin) && text[last].contains(&end));
                    // Whole, BEGIN only, END only, no marker, and every cut
                    // in two (each half, then the halves joined).
                    let mut stored = vec![
                        redact(&text.join("\n")),
                        redact(&text[..last].join("\n")),
                        redact(&text[1..].join("\n")),
                        redact(&text[1..last].join("\n")),
                    ];
                    for cut in 1..text.len() {
                        let head = redact(&text[..cut].join("\n"));
                        let tail = redact(&text[cut..].join("\n"));
                        stored.push(redact(&format!("{head}\n{tail}")));
                        stored.extend([head, tail]);
                    }
                    // Each full row read alone, all its lines.
                    for source in 1..rows.len() {
                        let alone: Vec<&str> = shown
                            .iter()
                            .filter(|(.., from)| *from == source)
                            .map(|(line, ..)| line.as_str())
                            .collect();
                        stored.push(redact(&alone.join("\n")));
                    }
                    for kept in &stored {
                        let kept: HashSet<&str> = kept.split('\n').collect();
                        for (line, held, _) in &shown {
                            assert!(
                                held.trim_end_matches('=').is_empty()
                                    || !kept.contains(line.as_str()),
                                "{label} behind {name} at {cols} columns: {line:?} in {kept:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn rows_only_a_key_explains_go_before_between_and_after_marker_cuts() {
        let r = REDACTED;
        let (begin, end) = markers("RSA PRIVATE KEY");
        let rows = fake_rows(97, 64);
        let row = &rows[0];
        let block = format!("{begin}\n{}\n{end}", rows.join("\n"));
        for (text, stored) in [
            (
                format!("{row}\n$ cat key\n{block}\n$ ls\n{row}"),
                format!("{r}\n$ cat key\n{r}\n$ ls\n{r}"),
            ),
            (
                format!("{row}\n$ ls\n{row}\n$ ls\n{block}"),
                format!("{r}\n$ ls\n{r}\n$ ls\n{r}"),
            ),
            // A row goes whole: its CR too, as gutter.
            (format!("$ a\r\n{row}\r\n$ b"), format!("$ a\r\n{r}\n$ b")),
            // A BEGIN at a text's end takes the rest of its line, here rows
            // `echo $KEY` printed on it.
            (
                format!("$ echo $KEY\n{begin} {}", rows[..2].join(" ")),
                format!("$ echo $KEY\n{r}"),
            ),
            // A BEGIN goes to the first END after it, whatever its label, as
            // in the node's rule.
            (
                format!(
                    "{begin}\n{}\n-----END EC PRIVATE KEY-----\n$ ls",
                    rows.join("\n")
                ),
                format!("{r}\n$ ls"),
            ),
        ] {
            assert_eq!(redact(&text), stored);
        }
    }

    #[test]
    fn a_long_row_and_the_shorter_key_row_it_wraps_into_are_one_row() {
        let r = REDACTED;
        let (begin, end) = markers("RSA PRIVATE KEY");
        let row59 = format!("{}Ab1", "Ab+/".repeat(14));
        let row64 = "Ab+/".repeat(16);
        let boxed = format!("\u{2502} {row64}\n \u{2502}");
        let (row30, row40) = ("Ab+/".repeat(7) + "Ab", "Ab+/".repeat(10));
        let (row20, row25) = ("Ab+/".repeat(5), "Ab+/".repeat(6) + "A");
        let upper = "A".repeat(70);
        let hex = "9F86D081884C7D659A2FEAA0C55AD015A3BF4F1B2B0B822CD15D6C15B0F00A08";
        for (text, stored) in [
            // 59 characters alone stay; with the rest of a 64-character row
            // below, as a terminal 59 columns wide wraps it, they go.
            (format!("$ a\n{row59}\n$ b"), format!("$ a\n{row59}\n$ b")),
            (
                format!("$ a\n{row59}\nAb+/A\n$ b"),
                format!("$ a\n{r}\n$ b"),
            ),
            // A line wraps only onto one no longer than itself, and goes on
            // only as wide as the first: a list that narrows stays apart.
            (
                format!("$ a\n{row25}\n{row20}\n{row20}\n$ b"),
                format!("$ a\n{row25}\n{row20}\n{row20}\n$ b"),
            ),
            (
                format!("$ a\n{row20}\n{row20}\n{row20}\n$ b"),
                format!("$ a\n{r}\n$ b"),
            ),
            (
                format!("$ a\n{row40}\n{row30}\n$ b"),
                format!("$ a\n{r}\n$ b"),
            ),
            (
                format!("$ a\n{row30}\n{row40}\n$ b"),
                format!("$ a\n{row30}\n{row40}\n$ b"),
            ),
            // Up from an END too, only a row's last line may be narrower than
            // its first: 40, 30 and 20 are two rows, so the word above stays.
            (
                format!("$ a\nok\n{row40}\n{row30}\n{row20}\n{end}"),
                format!("$ a\nok\n{r}"),
            ),
            // A box wider than the terminal wraps its right border onto a
            // line alone, and the rows below it still go.
            (
                format!("$ a\n{begin}\n{boxed}\n{boxed}\n\u{2502} QQ==  \u{2502}"),
                format!("$ a\n{r}"),
            ),
            // Padding ends a key, so a padded row wraps onto nothing.
            (
                format!("$ a\nn4bQgYhMfWWaL+qgxVrQFaO/TxsrC4Is0V1sFbDwCgg=\n{row30}\n$ b"),
                format!("$ a\nn4bQgYhMfWWaL+qgxVrQFaO/TxsrC4Is0V1sFbDwCgg=\n{row30}\n$ b"),
            ),
            // A hex digest alone stays; with a lower-case key row under it,
            // the two read as one row of both cases and go.
            (format!("$ a\n{hex}\n$ b"), format!("$ a\n{hex}\n$ b")),
            (format!("$ a\n{hex}\nok\n$ b"), format!("$ a\n{r}\n$ b")),
            // A row only a key explains counts as a marker: the row touching
            // it may be short, and full rows below it go.
            (
                format!("$ a\nab\n{row64}\n{upper}\n$ b"),
                format!("$ a\n{r}\n$ b"),
            ),
            (format!("$ a\nab\n{row64}\n{end}"), format!("$ a\n{r}")),
        ] {
            assert_eq!(redact(&text), stored, "{text:?}");
        }
    }
}
