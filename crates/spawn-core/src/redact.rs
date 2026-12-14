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
//!   `PRIVATE-TOKEN`, `X-Auth-Token`). Only the two authorization headers
//!   keep a leading all-letter word as a scheme; every other credential
//!   header masks from its first value token, and when that token is an
//!   all-letter word followed by horizontal space(s) and a second token
//!   that is not itself a header marker, CLI flag or scheme word
//!   (`PRIVATE-TOKEN: Basic dXNlcjpwYXNz`, `X-Api-Key: lettersonly more`)
//!   both tokens collapse into one marker so the second token cannot
//!   survive raw. A following marker such as `Authorization:`, `Bearer`
//!   or `--password` stops the extension and is redacted by its own pass;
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
//!   explains: 60 or more base64 characters of both cases. A row may sit
//!   behind a terminal's gutter: spaces, `│ ┃ ║ |` and `⎿` around it, and
//!   line numbers followed by `→`, `:` or one of those. A removed line of a
//!   unified diff (`git diff`/`git show`/`git log -p`) carries one `-`
//!   gutter glued to each base64 row; that single dash is counted as a
//!   gutter too. After a lone `BEGIN`, the armor headers (`Version:`,
//!   `Comment:`, `Proc-Type:`, `DEK-Info:`) and the blank line ending them
//!   are stepped over to the body, and go with it (#362).

use std::borrow::Cow;
use std::ops::Range;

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
        }
        | EventKind::ToolCompleted {
            output_preview: Some(error),
            ..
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
        // A remote node's model call (AR-5C): its ids are the node's text.
        // Its message id is the cost fold's key: kept safe ([`safe_key`]),
        // so two calls stay two rows and a retry of one stays one, and no
        // credential text is kept.
        EventKind::ModelUsage {
            message_id, model, ..
        } => {
            *message_id = safe_key(message_id);
            clean(model);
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

/// The key a credential-bearing `text` is kept under:
/// `[redacted]:sha256:<32 hex>`, the first 128 bits of its SHA-256. The
/// same for the same text, distinct for distinct texts, no credential in
/// it; never a key [`safe_key`] keeps as sent.
pub(crate) fn redacted_key(text: &str) -> String {
    format!("{REDACTED}:sha256:{}", key_digest(text))
}

/// The first 128 bits of `text`'s SHA-256, in hex.
fn key_digest(text: &str) -> String {
    crate::node_proto::codec::sha256_hex(text.as_bytes())[..32].to_string()
}

/// The key `text` (a node's key or message id) is kept under, the same
/// for the same text and distinct for distinct texts, with no credential
/// in it:
///
/// - one holding a credential: `[redacted]:sha256:<32 hex>`, the first 128
///   bits of its SHA-256;
/// - one that reads as a generated key (it starts `[redacted]:` or
///   `literal:`): `literal:sha256:<32 hex>` of itself, so a plain key can
///   never alias a credential's;
/// - any other: itself.
pub(crate) fn safe_key(text: &str) -> String {
    if redact(text) != text {
        redacted_key(text)
    } else if text.starts_with(&format!("{REDACTED}:")) || text.starts_with("literal:") {
        format!("literal:sha256:{}", key_digest(text))
    } else {
        text.to_string()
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
/// Past other text on a lone marker's line, the key's rows beside it go only
/// this many or more together: a word alone beside prose stays.
const KEY_RUN: usize = 2;
/// A row of both cases this long only a key explains, marker or not.
const STRAY_KEY_ROW: usize = 60;

/// PEM private keys, in one pass that copies `text` only from its first
/// change. A `BEGIN` goes as one [`REDACTED`] to the first `END` after it,
/// whatever its label. A marker without its pair goes with the key's rows
/// beside it ([`key_row`]): full rows, and the key's last row, which may be
/// short, touching the `END` or ending the rows after the `BEGIN`. Rows go
/// whole, gutter and all. On the marker's own line only key tokens go
/// ([`beside_marker`]); other text there stays, and past it the rows go only
/// [`KEY_RUN`] or more together, in a cut of their own. Each text is redacted
/// on its own, so the middle of a key read in three parts has no marker: a
/// row only a key explains ([`stray_rows`]) goes wherever it is. A unified
/// diff's removed rows keep one glued `-` gutter, which [`unnumbered`] counts
/// like any other gutter; and a lone `BEGIN` steps over an armor header block
/// plus its blank line ([`armor_body_start`]) so the rows behind it are not
/// stranded. Unlike the node's rule: on a lone marker's own line the key's
/// tokens go and other text stays, past which the rows go only two or more
/// together, and an OpenPGP checksum line does not stop the rows above a
/// `PRIVATE KEY BLOCK`'s `END`.
/// Limit: a terminal narrower than its gutter plus a key row splits rows (#359).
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
        // The marker's cut, and the rows' own cut past other text, in order.
        let cuts = match (begins, end) {
            (true, Some((_, end, _))) => [(start, end), (end, end)],
            (true, None) => {
                let (inline, rows) = rows_below(&text[stop..]);
                [(start, stop + inline), (stop + rows.start, stop + rows.end)]
            }
            (false, _) => {
                let block = text[..stop].ends_with(" BLOCK-----");
                let (inline, rows) = rows_above(&text[at..start], block);
                [(at + rows.start, at + rows.end), (start - inline, stop)]
            }
        };
        for (from, to) in cuts.into_iter().filter(|(from, to)| from < to) {
            stray_rows(text, at, from, &mut cut);
            cut(from, to);
            at = to;
        }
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

/// What a `BEGIN` without an `END` takes after its dashes: the key tokens on
/// its line ([`beside_marker`]), then, unless the key ends there, the rows
/// below, each with the newline before it: full rows and a last row that may
/// be short. A well-formed armor prelude between the marker and the body —
/// [`armor_header`] lines (`Version:`, `Proc-Type:`, `DEK-Info:`, …) and the
/// one blank line that closes them, or a bare blank line — is stepped over
/// ([`armor_body_start`]) and joins the rows' cut: the block is key-shaped
/// and the headers are armor metadata, so failing closed takes them with the
/// body. Past gutter alone the rows join the marker's cut, the rest of the
/// line too; past other text, which stays, they go only [`KEY_RUN`] or more
/// together, in their own cut (the range, which starts at the prelude's
/// first line when one was stepped over).
fn rows_below(below: &str) -> (usize, Range<usize>) {
    let mut lines = below.split('\n');
    let line = lines.next().unwrap_or_default();
    let (inline, beyond) = beside_marker(line, false);
    if matches!(beyond, Beyond::End) {
        return (inline, 0..0);
    }
    // The body starts after the armor prelude when there is one; otherwise on
    // the first line after the marker's own line, as before.
    let body_start =
        armor_body_start(below, line.len()).unwrap_or_else(|| (line.len() + 1).min(below.len()));
    let mut pos = body_start;
    let mut count = 0;
    let mut last_end = body_start;
    for row in below.get(body_start..).unwrap_or("").split('\n') {
        let end = pos + row.len();
        let length = key_row(row).map_or(0, str::len);
        if length >= KEY_LAST_ROW {
            count += 1;
            last_end = end;
        }
        if length < KEY_ROW {
            break;
        }
        pos = end + 1;
    }
    let prelude = body_start > line.len() + 1;
    match beyond {
        Beyond::Gutter if count > 0 => (last_end, 0..0),
        Beyond::Text if count >= KEY_RUN => {
            let start = if prelude { line.len() + 1 } else { body_start };
            (inline, start..last_end)
        }
        _ => (inline, 0..0),
    }
}

/// What an `END` without its `BEGIN` takes before its dashes, in `above` (the
/// text since the last cut): the key tokens on its line ([`beside_marker`]),
/// then the full rows above, each with the newline after it. The row touching
/// the `END` may be the key's short last row, and directly above a `PRIVATE
/// KEY BLOCK`'s `END` (`block`) an OpenPGP checksum line may sit between them:
/// `=` and a CRC-24's four base64 digits ([`base64_digit`]; three bytes need
/// no padding), nothing else but gutter. Past gutter alone the rows join the
/// marker's cut, the line's gutter too; past other text, which stays, they go
/// only [`KEY_RUN`] or more together (the checksum line is no row), in their
/// own cut (the range).
fn rows_above(above: &str, block: bool) -> (usize, Range<usize>) {
    let (rows, line) = above.rsplit_once('\n').unwrap_or(("", above));
    let (inline, beyond) = beside_marker(line, true);
    let mut rows = rows.rsplit('\n').peekable();
    let checksum = |row: &&str| {
        block
            && unnumbered(row.trim_end_matches(gutter))
                .strip_prefix('=')
                .is_some_and(|crc| crc.len() == 4 && crc.bytes().all(base64_digit))
    };
    let mut taken = rows.next_if(checksum).map_or(0, |row| row.len() + 1);
    let mut count = 0;
    for (index, row) in rows.enumerate() {
        let length = key_row(row).map_or(0, str::len);
        if length < KEY_ROW && (index > 0 || inline > 0 || length < KEY_LAST_ROW) {
            break;
        }
        taken += row.len() + 1;
        count += 1;
    }
    let first = above.len() - line.len() - taken;
    match beyond {
        Beyond::Gutter if taken > 0 => (line.len() + taken, 0..0),
        Beyond::Text if count >= KEY_RUN => (inline, first..first + taken - 1),
        _ => (inline, 0..0),
    }
}

/// What a lone marker's own line holds past the key tokens beside it.
enum Beyond {
    /// Gutter alone: the key's rows go on past the line, in the marker's cut.
    Gutter,
    /// Other text, which stays: the rows past the line go only [`KEY_RUN`] or
    /// more together, in a cut of their own.
    Text,
    /// The key's short last token: the key ends on the line.
    End,
}

/// What a lone marker takes of its own line, counted from the marker, and
/// what the line holds past that ([`Beyond`]). Its tokens, split at spaces,
/// tabs and CRs (`paste` leaves a CRLF file's CRs between them), go from the
/// marker out while they are full rows ([`KEY_ROW`], padding included), and
/// so does the key's short last row next to one: touching the `END`, or after
/// the `BEGIN`'s full tokens. A token is bare base64 ([`bare_base64`]): with a
/// gutter or line number of its own, as in `42:Permissions`, it is other
/// text. The first other token stays, with the rest of the line. So a short
/// token alone beside a marker stays: prose shares that line more often than
/// a key's last row does.
fn beside_marker(line: &str, before_end: bool) -> (usize, Beyond) {
    let line = if before_end { unnumbered(line) } else { line };
    let pieces: Vec<&str> = if before_end {
        line.rsplit([' ', '\t', '\r']).collect()
    } else {
        line.split([' ', '\t', '\r']).collect()
    };
    // Each token's length as a key row, and how far from the marker it ends.
    let mut tokens = Vec::new();
    let mut edge = 0;
    for piece in pieces {
        edge += piece.len();
        if !piece.is_empty() {
            tokens.push((bare_base64(piece).map_or(0, str::len), edge));
        }
        edge += 1;
    }
    let length = |index: usize| tokens.get(index).map_or(0, |token| token.0);
    let mut taken = usize::from(before_end && length(0) >= KEY_LAST_ROW && length(1) >= KEY_ROW);
    while length(taken) >= KEY_ROW {
        taken += 1;
    }
    let last = !before_end && taken > 0 && length(taken) >= KEY_LAST_ROW;
    taken += usize::from(last);
    let far = taken.checked_sub(1).map_or(0, |index| tokens[index].1);
    let rest = if before_end {
        &line[..line.len() - far]
    } else {
        &line[far..]
    };
    let beyond = if last {
        Beyond::End
    } else if rest.trim_matches(gutter).is_empty() {
        Beyond::Gutter
    } else {
        Beyond::Text
    };
    (far, beyond)
}

/// Hands `cut` each row of `text[from..to]` that only a key explains: one
/// base64 token of [`STRAY_KEY_ROW`] characters or more, with both cases. No
/// hex digest has both, and a base64 SHA-256 is 44 characters.
fn stray_rows(text: &str, from: usize, to: usize, cut: &mut impl FnMut(usize, usize)) {
    let mut start = from;
    for row in text[from..to].split('\n') {
        let stray = row.len() >= STRAY_KEY_ROW
            && key_row(row).is_some_and(|token| {
                token.len() >= STRAY_KEY_ROW
                    && token.bytes().any(|byte| byte.is_ascii_uppercase())
                    && token.bytes().any(|byte| byte.is_ascii_lowercase())
            });
        if stray {
            cut(start, start + row.len());
        }
        start += row.len() + 1;
    }
}

/// The base64 a row holds once its gutter is off ([`bare_base64`]), or `None`.
/// The gutter is what a terminal draws around a file's rows, a closed set so
/// other text behind it stays: spaces, a bar (`│`, `┃`, `║`, `|`) or `⎿` on
/// either side, and a line number followed by `→`, `:` or one of those
/// (`cat -n`, `less -N`, `bat`, `grep -n`, a file-read tool).
fn key_row(row: &str) -> Option<&str> {
    bare_base64(unnumbered(row.trim_end_matches(gutter)))
}

/// `token` if it is base64 and nothing else: base64 digits ([`base64_digit`]),
/// then at most two `=` (PEM pads the end only).
fn bare_base64(token: &str) -> Option<&str> {
    let data = token.trim_end_matches('=');
    let base64 = data.bytes().all(base64_digit);
    (base64 && !data.is_empty() && token.len() - data.len() <= 2).then_some(token)
}

/// A base64 digit: `A-Za-z0-9+/`. The padding `=` is none.
fn base64_digit(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"+/".contains(&byte)
}

/// `row` without the gutter at its start, line numbers and all, and without
/// the one `-` gutter a unified-diff removed line carries. That dash is glued
/// to the content (`-MII…`), whereas a Markdown bullet is `- ` with a space;
/// the base64 check then rejects the space, so only the diff shape is peeled.
/// Exactly one dash comes off: `--flag` and `- prose` keep their leading
/// dash and fail the base64 row test.
fn unnumbered(row: &str) -> &str {
    let mut token = row.trim_start_matches(gutter);
    while let Some(rest) = token
        .strip_prefix(|c: char| c.is_ascii_digit())
        .map(|rest| rest.trim_start_matches(|c: char| c.is_ascii_digit()))
        .and_then(|rest| rest.strip_prefix(|c: char| c == '\u{2192}' || c == ':' || gutter(c)))
    {
        token = rest.trim_start_matches(gutter);
    }
    token.strip_prefix('-').unwrap_or(token)
}

/// Whether `line` is an armor header of a PEM/OpenPGP block: `Name: value`
/// with an RFC-style header name — a letter first, then letters, digits or
/// `-`. OpenPGP armor uses `Version:` and `Comment:` (RFC 4880); legacy
/// encrypted PEM uses `Proc-Type:` and `DEK-Info:` (RFC 1421). A terminal
/// gutter, a line number or a diff `-` around the line comes off first
/// ([`unnumbered`]). The value is not inspected: a header block is stepped
/// over only when a blank line closes it and key rows follow.
fn armor_header(line: &str) -> bool {
    let line = unnumbered(line.trim_end_matches(gutter));
    let Some((name, _)) = line.split_once(':') else {
        return false;
    };
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The offset in `below` where the base64 body starts after the armor prelude
/// immediately following a lone `BEGIN` marker's own line, whose remainder
/// is `line_len` bytes of `below`: zero or more [`armor_header`] lines
/// followed by exactly one blank line. A blank line with no headers is the
/// bare blank-line case (#362 gap 2). Returns `None` when the first line is
/// a key row or other text (the caller scans from `line_len + 1` as before),
/// or when header lines are not closed by a blank line: a malformed prelude is
/// not stepped over, so the old stop-at-the-first-header behavior holds.
fn armor_body_start(below: &str, line_len: usize) -> Option<usize> {
    let mut offset = line_len + 1;
    for line in below.get(offset..)?.split('\n') {
        let start = offset;
        let end = start + line.len();
        if armor_header(line) {
            offset = end + 1;
            continue;
        }
        if unnumbered(line).trim_matches(gutter).is_empty() {
            return Some((end + 1).min(below.len()));
        }
        return None;
    }
    None
}

/// A gutter character: white space but VT and U+0085 (as in the node's rule),
/// a bar or `⎿`.
fn gutter(c: char) -> bool {
    (c.is_whitespace() && !matches!(c, '\u{b}' | '\u{85}'))
        || "\u{2502}\u{2503}\u{2551}|\u{23bf}".contains(c)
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

/// `Bearer <token>`: the word stays, the token goes. A `--long-flag` in the
/// token position (`Bearer --password sample`) is a CLI flag, not a bearer
/// token: swallowing it would hide the flag from the [`flags`] pass and leave
/// its value raw. A single leading `-` (a base64url token such as
/// `-abcdefgh1234`) is still a token and is redacted.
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
            // The single exact flag boundary shared with
            // [`scheme_credential_is_boundary`]: only a token that is a
            // credential flag a later pass actually redacts (`--password`,
            // `-u`, or a credential-name `--flag=…` assignment) is left for
            // that pass. Every other long token — including a `--…`-shaped
            // bearer secret such as `--abcdefgh1234` — is the bearer
            // credential itself and is masked here.
            let credential_flag = is_credential_flag(&bytes[start..start + token]);
            if spaces > 0 && token >= 8 && !credential_flag {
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

/// The end of a credential-header value token: [`value_end`] at the usual
/// stops (`"`, `'`, `,`, `;`, `}`), then a trailing `)` / `]` is peeled
/// while that closing bracket is in excess of its opening counterpart in
/// the span. A header wrapped in parentheses or brackets
/// (`(X-Api-Key: Token demo123)`, `[X-Api-Key: Token demo123]`) keeps the
/// wrapper outside the collapsed span; balanced inner pairs (`foo(bar)`)
/// and an already-redacted `[redacted]` (one `[` and one `]`) stay whole.
/// Peeling iterates so interleaved wrappers (`demo)]`) come off together.
///
/// The four bracket counts are gathered in ONE forward pass over the
/// initial span and the closing counts are decremented in O(1) per peel,
/// so a value followed by a long run of unmatched closing brackets
/// (`sample` + 200_000 `]`) stays linear; rescanning the shrinking span on
/// every peel was O(N^2) CPU.
fn header_value_end(bytes: &[u8], start: usize) -> usize {
    let mut end = value_end(bytes, start, b"\"',;}");
    let mut open_parens = 0usize;
    let mut close_parens = 0usize;
    let mut open_brackets = 0usize;
    let mut close_brackets = 0usize;
    for &byte in &bytes[start..end] {
        match byte {
            b'(' => open_parens += 1,
            b')' => close_parens += 1,
            b'[' => open_brackets += 1,
            b']' => close_brackets += 1,
            _ => {}
        }
    }
    while end > start {
        let last = bytes[end - 1];
        let peel = (last == b')' && close_parens > open_parens)
            || (last == b']' && close_brackets > open_brackets);
        if !peel {
            break;
        }
        end -= 1;
        // The peeled trailing byte is the closing bracket just counted.
        if last == b')' {
            close_parens -= 1;
        } else if last == b']' {
            close_brackets -= 1;
        }
    }
    end
}

/// The ONE acceptance predicate for the bytes immediately after a GLUED
/// credential-header colon (`Name:value` with no space/quote). Both the
/// main [`headers`] scan (via [`glued_credential_colon_ok`]) and
/// [`next_header_marker`] call this, so the two sites can never disagree
/// about the same boundary. `rest` is the slice starting at the byte after
/// the colon. A real glued value starts with a non-empty, non-whitespace
/// byte that is not another colon (`Name::item`), not a quote/separator/
/// closing bracket (those are the spaced gate's shapes), and not a doubled
/// slash (an authority URL `Name://host/path`, owned by the URL passes).
/// A single leading slash (`Name:/path`) is accepted as a glued path-like
/// value.
fn accepts_glued_colon_after(rest: &[u8]) -> bool {
    let Some(&first) = rest.first() else {
        return false;
    };
    !first.is_ascii_whitespace()
        && first != b':'
        && !b"\"',;})]".contains(&first)
        && !rest.starts_with(b"//")
}

/// Whether a glued `Name:value` colon (no space or quote immediately after
/// it) may be read as a credential header. The caller has already classified
/// `name` (at `name_at`, ending at `colon_at`) as a credential header. The
/// shared after-colon boundary is [`accepts_glued_colon_after`]; the
/// caller-side guards keep the URL shapes the [`userinfo`] pass owns:
///
/// - a name directly after `scheme://` is URL userinfo
///   (`https://x-access-token:abc@github.com/o/r.git`);
/// - a classified name immediately after `@` whose glued value is a port
///   (`https://u:demo@x-token:8443?mode=1`) is an authority `host:port`,
///   but only when the single forward URL scan in [`headers`] recorded
///   `authority_host_start == Some(name_at)` for a REAL
///   `scheme://userinfo@` authority (the exact [`userinfo`] predicate, which
///   rejects an `@` sitting after a path such as
///   `https://example.test:8080/path/@X-Db-Password:123456`). A scheme-less
///   `@X-Db-Password:123456?mode=1` has no recorded authority and is a
///   glued header value and is masked. The tracked offset makes this check
///   O(1) per glued colon; the old backward scan was O(N^2) on long
///   `@name:1,` repeats.
fn glued_credential_colon_ok(
    bytes: &[u8],
    name_at: usize,
    colon_at: usize,
    authority_host_start: Option<usize>,
) -> bool {
    if name_at >= 3 && &bytes[name_at - 3..name_at] == b"://" {
        return false;
    }
    if !accepts_glued_colon_after(&bytes[colon_at + 1..]) {
        return false;
    }
    if name_at > 0
        && bytes[name_at - 1] == b'@'
        && authority_host_start == Some(name_at)
        && is_port(&bytes[colon_at + 1..value_end(bytes, colon_at + 1, b"\"',;})]")])
    {
        return false;
    }
    true
}

/// Forward-scan authority tracker for the glued-colon gate. When `at` is the
/// `:` of a `scheme://` separator, return the absolute offset of the first
/// host byte after the LAST `@` in the scheme URL part — but only when that
/// `@` is genuine userinfo under the exact [`userinfo`] predicate: no `/` in
/// the pre-`@` span, or a `user:password` colon whose password is not a
/// [`is_port`] shape (a `host:port` colon sitting after a path is rejected).
/// Returns `None` when `at` is not a `://` separator or the authority is not
/// real, so the caller keeps the most recent real authority. The bounded
/// forward scan stops at the first URL delimiter or the next `://`, so the
/// `[at + 3, url_end)` spans of repeated URLs are pairwise disjoint and the
/// total work over a whole input is O(N); the old unbounded `value_end`
/// scanned to EOF from every `://` and was O(N^2) on repeats such as
/// `"https://u:p@h.test/,".repeat(5_000)`. A comma is deliberately NOT a
/// stop: it is legal inside userinfo (`https://u:p,word@x-token:8443/path`),
/// and the next-`://` break still keeps repeated-URL spans disjoint. A
/// closing backtick IS a stop: a Markdown/shell-quoted URL
/// (`` `https://example.test`,@X-Db-Password:54321 ``) must end at the
/// backtick so the comma-`@` glued header after it is not read as this
/// authority's `host:port` (#555/#463.2). Balanced
/// bracket pairs inside the span are consumed rather than treated as stops:
/// an already-redacted userinfo password is the `[redacted]` marker, whose
/// closing `]` must not truncate the scan before the `@` (otherwise
/// re-redacting a redacted authority URL loses the host offset and the
/// glued-colon port exemption). An unmatched closing bracket still terminates
/// the span.
fn authority_host_start_at(bytes: &[u8], at: usize) -> Option<usize> {
    if !bytes[at..].starts_with(b"://") {
        return None;
    }
    let mut url_end = at + 3;
    let mut bracket_depth = 0usize;
    while url_end < bytes.len() {
        let byte = bytes[url_end];
        if matches!(byte, b'[' | b'(' | b'{') {
            bracket_depth += 1;
            url_end += 1;
            continue;
        }
        if matches!(byte, b']' | b')' | b'}') && bracket_depth > 0 {
            // Closing a bracket pair opened inside the span (e.g. the
            // `[redacted]` marker): consume it and keep scanning.
            bracket_depth -= 1;
            url_end += 1;
            continue;
        }
        if byte.is_ascii_whitespace()
            || matches!(
                byte,
                b'?' | b'#' | b'"' | b'\'' | b'<' | b'>' | b'`' | b';' | b'}' | b')' | b']'
            )
            || bytes[url_end..].starts_with(b"://")
        {
            break;
        }
        url_end += 1;
    }
    let url_part = &bytes[at + 3..url_end];
    let last_at = url_part.iter().rposition(|&b| b == b'@')?;
    let userinfo_is_real = !url_part[..last_at].contains(&b'/')
        || url_part[..last_at]
            .iter()
            .position(|&b| b == b':')
            .is_some_and(|colon| {
                !url_part[..colon].contains(&b'/')
                    && colon + 1 < last_at
                    && !is_port(&url_part[colon + 1..last_at])
            });
    userinfo_is_real.then_some(at + 3 + last_at + 1)
}

/// The LHS name of an adjacent assignment embedded in `second_tok`, if the
/// token is an assignment the downstream [`assignments`] pass owns:
///
/// - unquoted `lhs=rhs` with a non-empty alphanumeric/`_`/`-` name and a
///   non-empty rhs that is not only padding `=` (`stage=prod`,
///   `API_KEY=sample`; padded Base64 `YWRtaW46cGFzcw==` has a rhs of one
///   `=` after its first `=` and is not an assignment);
/// - quoted `lhs="val"` / `lhs='val'`: the token ends in a single `=`
///   (the byte at `second_end` is the quote opening the assigned value),
///   the header value did not itself open with that same quote
///   (`opening_quote`), and the quote is followed by a real value byte.
///
/// Returns the `lhs` byte slice (a sub-slice of `second_tok`).
fn adjacent_assignment_lhs<'a>(
    second_tok: &'a [u8],
    bytes: &[u8],
    second_end: usize,
    opening_quote: Option<u8>,
) -> Option<&'a [u8]> {
    if let Some(eq) = second_tok.iter().position(|&byte| byte == b'=')
        && eq > 0
        && second_tok[..eq]
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        let rhs = &second_tok[eq + 1..];
        if !rhs.is_empty() && !rhs.iter().all(|&byte| byte == b'=') {
            return Some(&second_tok[..eq]);
        }
    }
    if second_tok.len() > 1 && second_tok[second_tok.len() - 1] == b'=' {
        let eq = second_tok.len() - 1;
        if eq > 0
            && !second_tok[..eq].ends_with(b"=")
            && second_tok[..eq]
                .iter()
                .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
            && let Some(&quote) = bytes.get(second_end)
            && (quote == b'"' || quote == b'\'')
            && opening_quote != Some(quote)
            && let Some(&next) = bytes.get(second_end + 1)
            && !next.is_ascii_whitespace()
            && !b",;})]".contains(&next)
            && next != quote
        {
            return Some(&second_tok[..eq]);
        }
    }
    None
}

/// Whether `second_tok` is an adjacent assignment the BareValue collapse
/// must stop before, leaving it to the [`assignments`] pass to mask its own
/// secret value. BareValue keeps this broad behavior for ANY lhs
/// (`X-Api-Key: demo stage=prod` stops before `stage=prod`).
fn adjacent_assignment(
    bytes: &[u8],
    second_end: usize,
    second_tok: &[u8],
    opening_quote: Option<u8>,
) -> bool {
    adjacent_assignment_lhs(second_tok, bytes, second_end, opening_quote).is_some()
}

/// The trailing contiguous `[A-Za-z0-9_]+` identifier bytes of `lhs`. This
/// is the EXACT slice [`assignments`] extracts as a name immediately before
/// `=`: its `rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))`
/// stops at the last `-`/other separator, so `bypass-mode` yields `mode`
/// (not `bypass`), `API_KEY` yields `API_KEY`, and `X-Api-Key` yields `Key`.
/// Testing only this suffix keeps a hyphenated non-credential compound such
/// as `bypass-mode` (whose `bypass` contains the substring `PASS`) from being
/// mistaken for a secret name.
fn assignment_ident_suffix(lhs: &[u8]) -> &[u8] {
    let start = lhs
        .iter()
        .rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        .map_or(0, |bad| bad + 1);
    &lhs[start..]
}

/// Whether `second_tok` is an adjacent assignment whose LHS is itself a
/// credential name (`API_KEY="sample"`, `X-Api-Key=secret`,
/// `--password=…` via the header classifier). Only credential-LHS
/// assignments are a boundary for a SchemeCarrying credential: an arbitrary
/// `lhs=rhs` such as `Custom proof=sample` or `Custom bypass-mode=sample`
/// (the trailing ident suffix is `mode`, not a secret name) is part of the
/// scheme credential and is collapsed with the rest of the token, while a
/// credential-named assignment is left for the
/// [`assignments`]/[`headers`] pass that masks its value.
fn credential_name_assignment(
    bytes: &[u8],
    second_end: usize,
    second_tok: &[u8],
    opening_quote: Option<u8>,
) -> bool {
    adjacent_assignment_lhs(second_tok, bytes, second_end, opening_quote).is_some_and(|lhs| {
        classify_credential_header(lhs).is_some()
            || (!assignment_ident_suffix(lhs).is_empty()
                && secret_name(assignment_ident_suffix(lhs)))
    })
}

/// Whether `second_tok` introduces another header marker, a URL or an
/// already-redacted span rather than being a plain value token, so a
/// BareValue collapse stops before it and the marker's own pass redacts its
/// credential. A bare credential-header name is a marker only when it
/// actually introduces a separator: `Authorization:` (colon glued to the
/// name's end), `Authorization:Basic` (a glued colon inside the token),
/// or `X-Api-Key :` / `X-Api-Key =` (the name followed, after horizontal
/// whitespace/quotes, by its separator). The old unconditional
/// `classify_credential_header(second_tok)` branch misread a `-key` value
/// token such as `demo-key` as a header name and leaked the token after it.
fn next_header_marker(bytes: &[u8], second_end: usize, second_tok: &[u8]) -> bool {
    if second_tok.ends_with(b":")
        && classify_credential_header(&second_tok[..second_tok.len() - 1]).is_some()
    {
        return true;
    }
    if let Some(colon) = second_tok.iter().position(|&byte| byte == b':')
        && colon > 0
        && classify_credential_header(&second_tok[..colon]).is_some()
        && accepts_glued_colon_after(&second_tok[colon + 1..])
    {
        return true;
    }
    if classify_credential_header(second_tok).is_some() {
        let mut after = second_end;
        while bytes
            .get(after)
            .is_some_and(|byte| b" \t\"'".contains(byte))
        {
            after += 1;
        }
        if matches!(bytes.get(after), Some(b':' | b'=')) {
            return true;
        }
    }
    second_tok
        .windows(3)
        .any(|window| window == b"://".as_slice())
        || second_tok == REDACTED.as_bytes()
}

/// The ONE exact predicate for a whitespace-delimited token that is a
/// credential CLI flag a later pass (`flags` or `headers`) actually owns,
/// shared by the [`bearer`] scan and [`scheme_credential_is_boundary`] so
/// the two sites cannot drift into blunt `starts_with(b"--")` /
/// `first == b'-'` heuristics:
///
/// - the exact credential flags `-u` / `--user` / `--password` /
///   `--passwd` (the `flags` pass redacts their value, including the
///   `admin:password` half after `-u`'s colon), both as bare tokens and as
///   the `name` half of a `--user=admin:…` / `-u=…` assignment;
/// - a dash-prefixed `--name=value` assignment whose `name` (with or
///   without its leading dashes) is itself a credential name under
///   [`classify_credential_header`] or whose trailing identifier suffix (the
///   exact slice [`assignments`] inspects via
///   [`assignment_ident_suffix`]) is a [`secret_name`]
///   (`--api-key=secret`, `--password=…`). A quoted value stops at the
///   quote in `header_value_end`, leaving `--password=` here, which still
///   matches via the exact `--password` name or `secret_name("password")`.
///   Testing the suffix rather than the whole hyphenated name keeps
///   `--bypass-mode=sample` (suffix `mode`; `bypass` merely contains
///   `PASS`) a bearer credential the [`bearer`] pass masks whole.
///
/// Every other dash-shaped token — including a `--abcdefgh1234` bearer
/// secret or a bare `-abc` scheme credential — is NOT a flag and is masked
/// by the owning header/bearer pass.
fn is_credential_flag(tok: &[u8]) -> bool {
    if matches!(tok, b"-u" | b"--user" | b"--password" | b"--passwd") {
        return true;
    }
    if tok.starts_with(b"-")
        && let Some(eq) = tok.iter().position(|&byte| byte == b'=')
        && eq > 0
    {
        let name = &tok[..eq];
        // `&[u8]` has no `trim_start_matches(u8)` in this toolchain; skip
        // the leading dashes with a manual index.
        let mut bare_start = 0;
        while bare_start < name.len() && name[bare_start] == b'-' {
            bare_start += 1;
        }
        let bare = &name[bare_start..];
        if !bare.is_empty()
            && (matches!(name, b"-u" | b"--user" | b"--password" | b"--passwd")
                || classify_credential_header(name).is_some()
                || classify_credential_header(bare).is_some()
                || (!assignment_ident_suffix(bare).is_empty()
                    && secret_name(assignment_ident_suffix(bare))))
        {
            return true;
        }
    }
    false
}

/// Whether the token immediately after a [`CredentialHeader::SchemeCarrying`]
/// scheme word's horizontal gap is a following boundary rather than the
/// scheme's credential: an exact credential CLI flag / credential-name
/// `--flag=…` assignment (via the shared [`is_credential_flag`]), another
/// credential header marker / URL (via [`next_header_marker`]), or an
/// adjacent assignment whose LHS is itself a credential name (via
/// [`credential_name_assignment`]). In those shapes the alphabetic
/// scheme-shaped word is the actual lone credential and the caller masks
/// only it, leaving the boundary token for the pass that owns it (`flags`,
/// `headers` or `assignments`). An arbitrary `lhs=rhs` such as
/// `proof=sample` is NOT a boundary: it is part of the scheme credential
/// and is collapsed with the token. A token that is already the
/// [`REDACTED`] marker is deliberately NOT a boundary, so an idempotent
/// `Authorization: Basic [redacted]` keeps its scheme word and stays a fixed
/// point.
fn scheme_credential_is_boundary(
    bytes: &[u8],
    cred_end: usize,
    cred_tok: &[u8],
    opening_quote: Option<u8>,
) -> bool {
    if cred_tok == REDACTED.as_bytes() {
        return false;
    }
    is_credential_flag(cred_tok)
        || next_header_marker(bytes, cred_end, cred_tok)
        || credential_name_assignment(bytes, cred_end, cred_tok, opening_quote)
}

/// The shape of a credential header's value, which decides how much of the
/// value the header pass collapses into one [`REDACTED`] marker. This is
/// the single closed classification every header site matches on.
enum CredentialHeader {
    /// `Authorization` / `Proxy-Authorization` (RFC 7235):
    /// `scheme credentials`. The leading ASCII-letter scheme word
    /// (`Basic`, `Bearer`, `Digest`, a custom scheme such as `token`) is
    /// preserved and only the credential token is masked. A lone
    /// all-letter value with no following token is the credential itself.
    SchemeCarrying,
    /// Every other credential header (`Cookie`, `PRIVATE-TOKEN`,
    /// `X-Api-Key`, `X-Client-Secret`, `X-Db-Password`, ...): the value is
    /// secret from its first value token. When that first token is an
    /// ASCII all-letter word followed by horizontal space(s) and a second
    /// value token that is not itself a header marker, a CLI flag or a
    /// scheme word (e.g. `Basic dXNlcjpwYXNz` on `PRIVATE-TOKEN`,
    /// `Token 0123…` on `X-Api-Key`), the word is the first secret token
    /// rather than a scheme, so both tokens collapse into one marker and
    /// the second token cannot survive raw. A following marker such as
    /// `Authorization:`, `Bearer` or `--password` is not swallowed: the
    /// span stops before it so the marker's own pass can redact its
    /// credential.
    BareValue,
}

/// Classify a header name (matched case-insensitively on ASCII bytes) as a
/// credential header and report its value shape. Returns `None` for
/// ordinary headers. The name is lowercased once and matched as bytes;
/// both `&str` names (frozen predicate tests) and `&[u8]` slices (the
/// header scan and the two-token guard) are accepted.
fn classify_credential_header(name: impl AsRef<[u8]>) -> Option<CredentialHeader> {
    let name = name.as_ref().to_ascii_lowercase();
    match name.as_slice() {
        b"authorization" | b"proxy-authorization" => Some(CredentialHeader::SchemeCarrying),
        b"cookie" => Some(CredentialHeader::BareValue),
        rest if [&b"-token"[..], b"-key", b"-secret", b"-password"]
            .iter()
            .any(|suffix| rest.ends_with(suffix)) =>
        {
            Some(CredentialHeader::BareValue)
        }
        _ => None,
    }
}

/// The end of the value span a [`CredentialHeader::BareValue`] header
/// collapses into one [`REDACTED`] marker, starting at the first value
/// byte `start`. `opening_quote` is the quote that opened this header
/// value (consumed by the caller's leading skip), if any. The first value
/// token is always secret. When that token is an ASCII all-letter word
/// followed by horizontal space(s) (`' '`/`'\t'`, never `\n`) and a
/// second token, the scheme-shaped first word is itself a secret token
/// (`PRIVATE-TOKEN: Basic dXNlc…`), so the span extends through the
/// second token and both collapse together. The extension is guarded: a
/// second token that introduces another header separator
/// ([`next_header_marker`]), an adjacent `lhs=rhs` assignment
/// ([`adjacent_assignment`]), a CLI flag (`-…`) or a separator/closing
/// bracket is not swallowed; the span stops at the first token so the
/// following marker stays for its own pass. A second token that is the
/// word `Bearer` gets the dedicated lookahead below: the [`bearer`] pass
/// already masked a long token after it, and a short uncaught token is
/// collapsed through `Bearer` and a plain third token.
fn bare_value_end(bytes: &[u8], start: usize, opening_quote: Option<u8>) -> usize {
    let first_end = header_value_end(bytes, start);
    let all_letters =
        first_end > start && bytes[start..first_end].iter().all(u8::is_ascii_alphabetic);
    let mut second_start = first_end;
    while second_start < bytes.len() && b" \t".contains(&bytes[second_start]) {
        second_start += 1;
    }
    let extend_second = all_letters
        && second_start > first_end
        && bytes.get(second_start).is_some_and(|byte| {
            !byte.is_ascii_whitespace() && !b"\"',;})]".contains(byte) && *byte != b'-'
        });
    if !extend_second {
        return first_end;
    }
    // A closing wrapper bracket directly at the second token is not part
    // of the collapsed value span.
    if matches!(bytes.get(second_start), Some(b')' | b']')) {
        return first_end;
    }
    let second_end = header_value_end(bytes, second_start);
    let second_tok = &bytes[second_start..second_end];
    if adjacent_assignment(bytes, second_end, second_tok, opening_quote) {
        return first_end;
    }
    if second_tok.eq_ignore_ascii_case(b"bearer") {
        let mut after_bearer = second_end;
        while bytes
            .get(after_bearer)
            .is_some_and(|byte| b" \t".contains(byte))
        {
            after_bearer += 1;
        }
        // `Bearer [redacted]`: the bearer pass already consumed a long
        // token; keep that marker as its own span and stop at the first
        // value token so `X-Api-Key: [redacted] Bearer [redacted]` stands.
        if bytes
            .get(after_bearer..)
            .is_some_and(|rest| rest.starts_with(REDACTED.as_bytes()))
        {
            return first_end;
        }
        // A short token the bearer pass missed (`demo Bearer abc123`):
        // collapse through `Bearer`, and through a plain third token that
        // is not a flag, stop byte or next marker/assignment/URL/redaction.
        let mut span_end = second_end;
        if bytes.get(after_bearer).is_some_and(|byte| {
            !byte.is_ascii_whitespace() && !b"\"',;})]".contains(byte) && *byte != b'-'
        }) {
            let third_end = header_value_end(bytes, after_bearer);
            let third_tok = &bytes[after_bearer..third_end];
            if !adjacent_assignment(bytes, third_end, third_tok, opening_quote)
                && !next_header_marker(bytes, third_end, third_tok)
            {
                span_end = third_end;
            }
        }
        return span_end;
    }
    if next_header_marker(bytes, second_end, second_tok) {
        first_end
    } else {
        second_end
    }
}

/// A credential header, `Name: value` (or `=`), quoted or not: the name
/// stays. A [`CredentialHeader::SchemeCarrying`] header keeps its scheme
/// word (`Basic`, `token`); a [`CredentialHeader::BareValue`] header masks
/// from the first value token and, for an all-letter first word followed
/// by horizontal space(s) and a non-marker second token, collapses both
/// tokens into one marker. When the second token introduces another
/// header or a CLI flag (`Authorization:`, `Bearer`, `--password`), the
/// span stops at the first token so the following marker is handled by
/// its own pass. A long `Bearer` token is already gone ([`bearer`]).
fn headers(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    // Host start of the most recent REAL `scheme://userinfo@` authority
    // found by this single forward pass. The predicate is the exact
    // [`userinfo`] userinfo test (a `/` in the pre-`@` span means the `@`
    // is inside a path, not userinfo), so a later glued `Name:port` at this
    // offset is an authority `host:port` the [`userinfo`] pass owns.
    // Host start of the most recent REAL `scheme://userinfo@` authority seen
    // by this forward pass; the glued colon gate reads the recorded offset
    // in O(1) via [`glued_credential_colon_ok`].
    let mut authority_host_start: Option<usize> = None;
    while at < bytes.len() {
        if let Some(host_start) = authority_host_start_at(bytes, at) {
            authority_host_start = Some(host_start);
        }
        let boundary = at == 0 || !word_byte(bytes[at - 1]);
        let name_len = bytes[at..]
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'-')
            .count();
        let kind = if boundary && name_len > 0 {
            classify_credential_header(&bytes[at..at + name_len])
        } else {
            None
        };
        if let Some(kind) = kind {
            let mut start = at + name_len;
            // Skip horizontal space and quotes between the name and its
            // separator (a JSON key's closing quote, or `Name :`).
            while bytes
                .get(start)
                .is_some_and(|byte| b" \t\"'".contains(byte))
            {
                start += 1;
            }
            // A header's colon is followed by a space or a quote; a colon
            // glued to its value (`Authorization:Basic …`) is accepted for
            // a credential name when the URL/port guards pass; a colon
            // glued to a URL's userinfo (`token:pass@`) is left to
            // [`userinfo`] by [`glued_credential_colon_ok`].
            let separator = bytes.get(start).copied();
            let spaced = bytes
                .get(start + 1)
                .is_some_and(|byte| b" \t\"'".contains(byte));
            let glued = separator == Some(b':')
                && !spaced
                && glued_credential_colon_ok(bytes, at, start, authority_host_start);
            if separator == Some(b'=') || (separator == Some(b':') && (spaced || glued)) {
                start += 1;
                // Skip the whitespace/quote opening the value, remembering a
                // quote that opens the header value itself: a quoted
                // assignment later in the value must not be mistaken for the
                // header's own closing quote.
                let mut opening_quote = None;
                while let Some(&byte) = bytes.get(start) {
                    if !matches!(byte, b' ' | b'\t' | b'"' | b'\'') {
                        break;
                    }
                    if byte == b'"' || byte == b'\'' {
                        opening_quote = Some(byte);
                    }
                    start += 1;
                }
                // `start` is now `v_start`, the first value byte. The
                // SchemeCarrying arm may advance `start` past the scheme word
                // to the credential token; the helper returns that adjusted
                // start together with the collapse end.
                let (start, end) = match kind {
                    CredentialHeader::SchemeCarrying => {
                        scheme_carrying_span(bytes, start, opening_quote)
                    }
                    CredentialHeader::BareValue => {
                        (start, bare_value_end(bytes, start, opening_quote))
                    }
                };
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

/// Scan the end of one auth parameter (`name=value`) inside a
/// [`CredentialHeader::SchemeCarrying`] value, starting at the parameter
/// name `pos`.
///
/// The ordinary end is [`header_value_end`], which stops at the quote that
/// opens a quoted value. Two quote shapes need the span extended:
///
/// - **Escaped quote** (literal `name=\"value\"` bytes inside JSON or a
///   double-quoted shell argument): the stop quote is preceded by `=\`, so
///   scan past it. Backslash runs before a quote are classified by parity:
///   an even run (`k = 2, 4, …`) is the unescaped outer JSON/shell closing
///   quote and the scan stops BEFORE it; `k % 4 == 1` (`1, 5, …`) is the
///   parameter's own closing `\"` and the run plus quote are consumed;
///   `k % 4 == 3` (`3, 7, …`, e.g. `\\\"`) is an embedded escaped quote
///   inside the value and the scan skips past it. A bare `"` or newline
///   stops BEFORE that byte so the outer wrapper quote is always preserved;
///   EOF ends the span.
/// - **Unescaped quote** (`name="a b"` or an empty `name=""` / `name=''`):
///   the bounded scan to the matching quote (backslash escapes skipped),
///   stopping at newline/EOF. The header's own wrapper quote
///   (`opening_quote`) and a quote followed by whitespace or a separator are
///   not treated as the parameter's opening quote.
///
/// Otherwise the ordinary [`header_value_end`] is returned unchanged.
fn scan_auth_param_end(bytes: &[u8], pos: usize, opening_quote: Option<u8>) -> usize {
    let end = header_value_end(bytes, pos);
    // Escaped quote branch: the token stopped at the `"` of a literal `=\"`.
    if end >= pos + 2
        && bytes[end - 2] == b'='
        && bytes[end - 1] == b'\\'
        && bytes.get(end) == Some(&b'"')
    {
        // The stop quote is the opening quote of a literal `=\"...`
        // parameter. Walk the value classifying runs of consecutive
        // backslashes `k` immediately before a quote, so nested JSON/shell
        // escaping is handled by parity on the raw bytes:
        // - `k % 2 == 0` (`2, 4, ...`): the quote is the unescaped outer
        //   JSON/shell closing quote -> stop BEFORE it (`scan + k`);
        // - `k % 4 == 1` (`1, 5, ...`): the parameter's own closing
        //   `\"` -> consume the whole run and the quote (`scan + k + 1`);
        // - `k % 4 == 3` (`3, 7, ...`): an embedded escaped quote inside
        //   the value (`\\\"`) -> skip past it and keep scanning.
        let mut scan = end + 1;
        while scan < bytes.len() {
            let byte = bytes[scan];
            if byte == b'\n' || byte == b'"' {
                // A bare quote/newline ends the parameter; stop BEFORE the
                // byte so the outer wrapper quote is preserved.
                return scan;
            }
            if byte != b'\\' {
                scan += 1;
                continue;
            }
            let mut k = 1usize;
            while scan + k < bytes.len() && bytes[scan + k] == b'\\' {
                k += 1;
            }
            let after_run = bytes.get(scan + k).copied();
            // A double-quoted shell line continuation is an ODD run of
            // backslashes immediately followed by LF (`…left\<newline>…`):
            // the final backslash escapes the newline, so the credential
            // continues on the next physical line. Consume the run and the
            // LF and keep scanning so the tail secret is covered by the same
            // span (#555/#463.1). An even run pairs the backslashes and the
            // LF is a real line end, which the top-of-loop newline check
            // stops at before this point.
            if after_run == Some(b'\n') && k % 2 == 1 {
                scan += k + 1;
                continue;
            }
            if after_run != Some(b'"') {
                // The backslash run is not followed by a quote: skip it.
                scan += k;
                continue;
            }
            match k % 4 {
                1 => return scan + k + 1,
                3 => scan += k + 1,
                _ => return scan + k,
            }
        }
        return scan;
    }
    // Unescaped quote branch (R7 behavior preserved; empty quoted values
    // `name=""` / `name=''` enter here because the byte right after the
    // opening quote is the matching closing quote). The header's own wrapper
    // quote is still excluded by `opening_quote != Some(quote)`.
    if end > pos
        && bytes[end - 1] == b'='
        && let Some(&quote) = bytes.get(end)
        && (quote == b'"' || quote == b'\'')
        && opening_quote != Some(quote)
        && let Some(&next) = bytes.get(end + 1)
        && !next.is_ascii_whitespace()
        && !b",;})]".contains(&next)
    {
        let mut scan = end + 1;
        let mut closing = None;
        while scan < bytes.len() {
            let byte = bytes[scan];
            if byte == b'\n' {
                break;
            }
            if byte == b'\\' {
                // Skip the escape and the escaped byte.
                scan = (scan + 2).min(bytes.len());
                continue;
            }
            if byte == quote {
                closing = Some(scan);
                break;
            }
            scan += 1;
        }
        return match closing {
            Some(close) => close + 1,
            None => scan,
        };
    }
    end
}

/// If `pos` starts an auth-parameter name under the mandated simplified
/// RFC 7235 prefix grammar `[A-Za-z0-9][A-Za-z0-9_-]*=`, return the offset
/// of the `=`. A colon after the name (`X-Api-Key:`) or a leading quote
/// (`"user":`) fails the prefix.
fn auth_param_eq_at(bytes: &[u8], pos: usize) -> Option<usize> {
    if !bytes.get(pos).is_some_and(u8::is_ascii_alphanumeric) {
        return None;
    }
    let mut i = pos + 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-')) {
        i += 1;
    }
    (bytes.get(i) == Some(&b'=')).then_some(i)
}

/// Extend a SchemeCarrying collapse span across RFC 7235 comma-separated
/// auth parameters (`Digest username="Mufasa", realm="test",
/// response="6629fae4"`). A comma separator may be preceded by horizontal
/// whitespace (`username="u" , response=...`): the loop peeks past ` ` /
/// `\t` before testing for the comma, but the whitespace + comma are folded
/// into the span ONLY when the following segment has a real `name=` prefix
/// with a non-empty value byte right after `=` (not EOF, whitespace, a
/// structural separator, or the header's own wrapper quote); otherwise the
/// loop breaks with `end` still on the previous parameter's end, so trailing
/// horizontal whitespace is never swallowed. A plain single token/base64
/// credential, a JSON key (`"user":`), or a following header
/// (`X-Api-Key: secret`) breaks the loop and leaves that segment to its own
/// pass. Each parameter end is scanned by [`scan_auth_param_end`].
fn auth_param_list_end(bytes: &[u8], mut end: usize, opening_quote: Option<u8>) -> usize {
    loop {
        let mut comma_pos = end;
        while bytes
            .get(comma_pos)
            .is_some_and(|byte| matches!(*byte, b' ' | b'\t'))
        {
            comma_pos += 1;
        }
        if bytes.get(comma_pos) != Some(&b',') {
            break;
        }
        let mut next_pos = comma_pos + 1;
        while bytes
            .get(next_pos)
            .is_some_and(|byte| matches!(*byte, b' ' | b'\t'))
        {
            next_pos += 1;
        }
        let Some(eq_at) = auth_param_eq_at(bytes, next_pos) else {
            break;
        };
        let value_pos = eq_at + 1;
        let value_is_real = bytes.get(value_pos).is_some_and(|byte| {
            !byte.is_ascii_whitespace()
                && !matches!(*byte, b',' | b';' | b'}' | b')' | b']')
                && Some(*byte) != opening_quote
        });
        if !value_is_real {
            break;
        }
        end = scan_auth_param_end(bytes, next_pos, opening_quote);
    }
    end
}

/// Collapse span for a [`CredentialHeader::SchemeCarrying`] header value
/// (`Basic <credentials>` / `Bearer <token>` / a custom `scheme …`).
///
/// The alphabetic word at `start` is the scheme when it is followed by one
/// or more horizontal spaces and a non-marker second token; in that case the
/// returned start advances to the credential token and `has_scheme` is set.
/// If the token after the gap is itself a CLI flag, another header/URL or an
/// adjacent assignment, the alphabetic word is the lone credential and
/// `start` stays on it so the boundary pass owns the following marker.
///
/// The collapse end is [`scan_auth_param_end`] (the ordinary header-value end
/// plus escaped/unescaped quoted-param extension); when the scheme word was
/// actually advanced past, [`auth_param_list_end`] additionally walks RFC
/// 7235 comma-separated parameters so every `name=value` pair of a `Digest`
/// challenge collapses into the single marker.
fn scheme_carrying_span(
    bytes: &[u8],
    mut start: usize,
    opening_quote: Option<u8>,
) -> (usize, usize) {
    let mut has_scheme = false;
    let word = bytes[start..]
        .iter()
        .take_while(|byte| byte.is_ascii_alphabetic())
        .count();
    if word > 0 {
        let scheme_end = start + word;
        let gaps = bytes[scheme_end..]
            .iter()
            .take_while(|byte| **byte == b' ' || **byte == b'\t')
            .count();
        if gaps > 0 {
            let cred_start = scheme_end + gaps;
            if bytes
                .get(cred_start)
                .is_some_and(|byte| !byte.is_ascii_whitespace() && !b"\"',;})]".contains(byte))
            {
                let cred_end = header_value_end(bytes, cred_start);
                let cred_tok = &bytes[cred_start..cred_end];
                if !scheme_credential_is_boundary(bytes, cred_end, cred_tok, opening_quote) {
                    start = cred_start;
                    has_scheme = true;
                }
            }
        }
    }
    let end = scan_auth_param_end(bytes, start, opening_quote);
    let end = if has_scheme {
        auth_param_list_end(bytes, end, opening_quote)
    } else {
        end
    };
    (start, end)
}

/// End of the authority-ish token starting just after a `scheme://` in the
/// [`userinfo`] pass. The scan is bounded to ONE URL/list segment so a
/// comma-separated list of authenticated URLs cannot collapse into one span
/// and the per-`://` scans over a long URL list stay linear (#555/#459).
///
/// Boundaries:
/// - Hard stops always: ASCII whitespace, the quote/URL terminators
///   (`? # " ' < >`), a closing backtick (a Markdown/shell-quoted URL such
///   as `` `https://…` ``), and the start of the next `://`.
/// - Soft list/wrapper separators `, ; } ) ]` stop the scan only ONCE the
///   userinfo `@` has been consumed (we are past `user:pass@` in the
///   host/path or at a list delimiter). Before that `@` the same bytes are
///   legal inside the userinfo (RFC 3986 sub-delims and an escaped marker),
///   so `https://u:p,word@x-token:8443/path` and a password holding `]`
///   still scan to the real last `@` and redact whole. This keeps the R8/R9
///   comma-in-userinfo contract while the post-`@` comma in
///   `https://u:p@h.test/,https://u:p@h.test/,` terminates the first URL.
///
/// `/` and `@` are never stops: a password may hold both
/// (`user:p@ss/w@host`), and the last-`@` userinfo test in [`userinfo`]
/// finds the real userinfo/host boundary.
fn userinfo_token_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    let mut seen_userinfo_at = false;
    while end < bytes.len() {
        let byte = bytes[end];
        if byte == b'@' {
            seen_userinfo_at = true;
        }
        let hard_stop = byte.is_ascii_whitespace()
            || matches!(byte, b'?' | b'#' | b'"' | b'\'' | b'<' | b'>' | b'`')
            || bytes[end..].starts_with(b"://");
        let soft_boundary = matches!(byte, b',' | b';' | b'}' | b')' | b']');
        if hard_stop || (soft_boundary && seen_userinfo_at) {
            break;
        }
        end += 1;
    }
    end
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
            let end = userinfo_token_end(bytes, start);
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

/// `8080/…`, `8443?…` or `8443#…`: digits up to the first URL terminator
/// (`/`, `?`, `#`) or the end read as a port. Accepting `?`/`#` lets the
/// glued-header port guard recognize `@x-token:8443?mode=1` and
/// `@x-token:8443#frag` as an authority `host:port` the [`userinfo`] pass
/// owns, rather than swallowing the port and query/fragment as a header
/// value.
fn is_port(after_colon: &[u8]) -> bool {
    let digits = after_colon
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    digits > 0
        && after_colon
            .get(digits)
            .is_none_or(|byte| matches!(*byte, b'/' | b'?' | b'#'))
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
                // The value gap is spaces or an `=` separator only, matching
                // `main`. A TAB is a field separator in TSV / `sort` output
                // (`sort -u\tlogs:today`): accepting it here made the exact
                // `-u` flag arm treat the next tab-separated field's
                // `colon:value` as `-u`'s user:password and over-redact it.
                // Tab-separated credential flags are not a supported shape;
                // the bearer/header passes keep their own horizontal gaps.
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
