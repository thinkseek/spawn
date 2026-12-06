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

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::{REDACTED, private_keys, redact, redact_event};
    use crate::event::EventKind;
    use sha2::{Digest, Sha256};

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

    /// #555/#459: two comma-separated authenticated URLs must stay two
    /// independently redacted URLs — the scan must not cross the comma and
    /// the next `://` to the last `@` and collapse the list into one span.
    #[test]
    fn userinfo_bounds_comma_separated_authenticated_urls() {
        let r = REDACTED;
        let input = "https://u:p@h.test/,https://u:p@h.test/,";
        assert_eq!(
            redact(input),
            format!("https://u:{r}@h.test/,https://u:{r}@h.test/,")
        );

        // A list with DISTINCT passwords must mask each one separately and
        // never let the second password survive inside a collapsed span.
        let distinct = "https://u:secret-one@h1.test/,https://u:secret-two@h2.test/,";
        let out = redact(distinct);
        assert!(out.contains("https://u:[redacted]@h1.test/,"));
        assert!(out.contains("https://u:[redacted]@h2.test/,"));
        assert!(!out.contains("secret-one"), "first password leaked: {out}");
        assert!(!out.contains("secret-two"), "second password leaked: {out}");
        assert_eq!(
            out.matches(REDACTED).count(),
            2,
            "one marker per URL: {out}"
        );
    }

    /// #555/#459: bounding at separators must not truncate the legal `@`
    /// and `/` inside a password (`user:p@ss/w@host`): the last `@` is the
    /// userinfo/host boundary and the whole embedded password goes.
    #[test]
    fn userinfo_keeps_at_and_slash_inside_password_while_bounding() {
        let r = REDACTED;
        assert_eq!(
            redact("https://user:p@ss/w@host.example/x"),
            format!("https://user:{r}@host.example/x")
        );
        // The established `hun@ter2pass` / `hun/ter2pass` shapes stay whole.
        assert_eq!(
            redact("psql postgres://spawn:hun@ter2pass@db/spawn"),
            format!("psql postgres://spawn:{r}@db/spawn")
        );
        assert_eq!(
            redact("psql postgres://spawn:hun/ter2pass@db/spawn"),
            format!("psql postgres://spawn:{r}@db/spawn")
        );
    }

    /// #555/#459: a long list of passwordless URLs must be handled in
    /// linear time and come back byte-identical. The old unbounded scan
    /// re-scanned the remaining suffix from every `://` (O(N^2)); the
    /// bounded token scan makes each scheme's scan local.
    #[test]
    fn userinfo_long_passwordless_url_list_is_linear_and_unchanged() {
        let list = "https://h.test/,".repeat(100_000);
        let started = std::time::Instant::now();
        let out = redact(&list);
        assert_eq!(out, list, "passwordless URL list must be unchanged");
        assert_eq!(out.matches("://").count(), 100_000);
        // Generous debug-build bound; the fixed scan is a single linear pass
        // over ~1.7 MB. A reverted O(N^2) scan would not finish here.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "long URL list took {:?}",
            started.elapsed()
        );
    }

    /// #555/#463.1: an odd run of backslashes immediately before a LF inside
    /// an escaped `\"...\"` auth parameter is a double-quoted shell line
    /// continuation; the scan must consume the `\<newline>` and keep covering
    /// the secret on the next physical line instead of stopping at the LF.
    #[test]
    fn scan_auth_param_end_consumes_odd_backslash_newline_continuation() {
        // Raw bytes: curl -H "Authorization: Custom proof=\"PASSWORD='left\
        // suffixSecret'\"" https://example.test
        let input = "curl -H \"Authorization: Custom proof=\\\"PASSWORD='left\\\
                     \nsuffixSecret'\\\"\" https://example.test";
        let out = redact(input);
        assert!(
            !out.contains("suffixSecret"),
            "continuation tail secret must be redacted: {out}"
        );
        assert!(
            !out.contains("PASSWORD='left"),
            "first-line secret must be redacted: {out}"
        );
        assert!(
            out.contains(REDACTED),
            "must insert the redaction marker: {out}"
        );
        assert!(
            out.contains("https://example.test"),
            "the trailing URL must survive: {out}"
        );

        // Direct helper pin: the span from the `proof` name runs past the
        // continuation newline to the parameter's own closing escaped quote.
        let bytes = input.as_bytes();
        let proof = input.find("proof=").expect("proof param");
        let end = super::scan_auth_param_end(bytes, proof, None);
        let span = &input[proof..end];
        assert!(
            span.contains('\n') && span.contains("suffixSecret"),
            "scan must cross the continuation and cover the tail: {span:?}"
        );
    }

    /// #555/#463.2: a backtick-quoted URL followed by a comma and a glued
    /// `@X-Db-Password:54321` must end the authority scan at the backtick;
    /// the trailing `Name:port` is then a credential header the header pass
    /// masks, not an authority `host:port` the URL pass owns.
    #[test]
    fn authority_scan_respects_backtick_url_boundary() {
        let input = "`https://example.test`,@X-Db-Password:54321";
        // The helper itself must report no real authority for the backtick
        // URL (the scan stops at the closing backtick, before the comma/@).
        let scheme = input.find("://").expect("scheme") - 3;
        assert_eq!(
            super::authority_host_start_at(input.as_bytes(), scheme),
            None,
            "backtick URL must not establish an authority host offset"
        );

        let out = redact(input);
        assert!(
            !out.contains("54321"),
            "the glued password/port value must be masked: {out}"
        );
        assert!(
            out.contains("X-Db-Password:"),
            "the credential header name must stay: {out}"
        );
        assert!(
            out.contains("`https://example.test`"),
            "the backtick URL must survive intact: {out}"
        );
        assert!(out.contains(REDACTED), "expected a redaction marker: {out}");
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
        // Any label ending in PRIVATE KEY: a TPM's key file.
        let tpm =
            format!("-----BEGIN TSS2 PRIVATE KEY-----\n{rows}\n-----END TSS2 PRIVATE KEY-----");
        assert_eq!(redact(&tpm), REDACTED);
        // A key in an environment variable, as `env` prints it, goes whole
        // before the assignment rule takes its value up to the first space.
        let env = format!("SSH_KEY={begin}\n{rows}\n{end}");
        assert_eq!(redact(&env), format!("SSH_KEY={REDACTED}"));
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
        let (_, pgp) = markers("PGP PRIVATE KEY BLOCK");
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
            // Digits are base64: a last row of digits goes too.
            (format!("Done\nAKj34Gkx\n12==\n{end}"), format!("Done\n{r}")),
            // A number, one space and a short word beside a lone marker has
            // the shape of a `less -N` key's short last row, so it goes; with
            // no marker it stays (below).
            (format!("      7 passed\n{end}"), r.to_string()),
            (
                format!("{begin}\n      7 passed\nDone"),
                format!("{r}\nDone"),
            ),
            // On a marker's own line a token of 8 with its padding is full.
            (format!("AKj34G== {end}"), r.to_string()),
            (format!("{begin} AKj34G=="), r.to_string()),
            // OpenPGP's checksum line, `=` and four base64 digits (`+`, `/`
            // and digits too), sits between the key's rows and its END, and
            // is no row of a run past other text; `=` and three or five is no
            // checksum, nor `=` and a space, nor a line above an RSA key's END.
            (
                format!("Done\nAKj34Gkx\nQQ==\n=HCeX\n{pgp}"),
                format!("Done\n{r}"),
            ),
            (format!("Done\nQQ==\n=2026\n{pgp}"), format!("Done\n{r}")),
            (format!("Done\nQQ==\n=HC+/\n{pgp}"), format!("Done\n{r}")),
            (
                format!("Deployment\n=HCeX\nA PGP key ends with {pgp} here."),
                format!("Deployment\n=HCeX\nA PGP key ends with {r} here."),
            ),
            (format!("Done\n=abc\n{pgp}"), format!("Done\n=abc\n{r}")),
            (format!("Done\n=HCeXY\n{pgp}"), format!("Done\n=HCeXY\n{r}")),
            (format!("Done\n= 2026\n{pgp}"), format!("Done\n= 2026\n{r}")),
            (format!("Done\n=2026\n{end}"), format!("Done\n=2026\n{r}")),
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
        // The same rows on a lone marker's own line, as `paste -s` joins all or
        // some of them: the short last row goes next to a full one, the rows
        // go on past the line, and the text beyond the key stays.
        let [full, next, last] = &rows;
        for (text, stored) in [
            (
                format!("Done\n{full} {next} {last} {end}"),
                format!("Done\n{r}"),
            ),
            (
                format!("Done\n{full}\n{next}\t{last} {end}"),
                format!("Done\n{r}"),
            ),
            (
                format!("{begin} {full} {next} {last}\nDone"),
                format!("{r}\nDone"),
            ),
            (
                format!("{begin} {full}\n{next}\n{last}\nDone"),
                format!("{r}\nDone"),
            ),
            // Two spaces between tokens; a 1-character token is no key's.
            (format!("Done\n{full}  {last} {end}"), format!("Done\n{r}")),
            (format!("{full} x {end}"), format!("{full} x {r}")),
        ] {
            assert_eq!(redact(&text), stored);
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
        // A label with lower-case letters is no marker, as in the node's rule.
        let text = "-----BEGIN My PRIVATE KEY-----\nAKj34Gkx\n-----END My PRIVATE KEY-----";
        assert_eq!(redact(text), text);
        // Prose on a lone marker's own line stays, a short word beside the
        // marker too, and so does all beyond it.
        for (line, stored) in [
            (
                format!("An RSA key ends with {end} here."),
                format!("An RSA key ends with {REDACTED} here."),
            ),
            (format!("{begin} and more"), format!("{REDACTED} and more")),
            (format!("{begin} (PKCS#1)"), format!("{REDACTED} (PKCS#1)")),
        ] {
            assert_eq!(redact(&line), stored);
            assert_eq!(
                redact(&format!("Done\n{line}\nDone")),
                format!("Done\n{stored}\nDone")
            );
        }
        // A box's border after a lone BEGIN stays when no key row follows.
        assert_eq!(
            redact(&format!("│ 1:{begin} │")),
            format!("│ 1:{REDACTED} │")
        );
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
            // The row first, in the middle, and last with no newline after it.
            for text in [format!("{row}\nafter"), format!("before\n{row}\nafter"), format!("before\n{row}")] {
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

    #[test]
    fn rows_beside_a_lone_marker_go_whatever_else_its_line_holds() {
        let r = REDACTED;
        let (begin, end) = markers("RSA PRIVATE KEY");
        // A 121-byte key's rows: 64, 64 and a 36-character last row.
        let rows = fake_rows(121, 64);
        let (full, next, last) = (&rows[0], &rows[1], &rows[2]);
        assert_eq!(last.len(), 36);
        // A diff's added key, a quoted marker, a word before it and a comment
        // after a BEGIN: that text stays, and the rows go in their own cut.
        for (text, stored) in [
            (
                format!("+{full}\n+{next}\n+{last}\n+{end}"),
                format!("{r}\n+{r}"),
            ),
            (
                format!("{full}\n{next}\n{last}\n'{end}'"),
                format!("{r}\n'{r}'"),
            ),
            (
                format!("{full}\n{next}\n{last}\nfoo {end}"),
                format!("{r}\nfoo {r}"),
            ),
            (
                format!("{begin} # mine\n{full}\n{next}\n{last}\nnext line"),
                format!("{r} # mine\n{r}\nnext line"),
            ),
            (
                format!("{begin} # mine\n{full}\nQQ==\nnext line"),
                format!("{r} # mine\n{r}\nnext line"),
            ),
            // A key file with CRLF line ends, its rows joined by `paste`: a CR
            // splits the tokens like a space, before an END and after a BEGIN.
            (
                format!("out:\r\n{full}\r {last}\r {end}\r\n"),
                format!("out:\r\n{r}\r\n"),
            ),
            (
                format!("{begin}\r {full}\r {next}\r\nnext line\r\n"),
                format!("{r}\r\nnext line\r\n"),
            ),
        ] {
            assert_eq!(redact(&text), stored);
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
            // Key rows `echo $KEY` printed on a BEGIN's line go with it, here
            // at the text's end.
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
            // A lone END keeps no later BEGIN from its own END.
            (format!("{end}\n$ ls\n{block}"), format!("{r}\n$ ls\n{r}")),
        ] {
            assert_eq!(redact(&text), stored);
        }
    }

    #[test]
    fn pr357_review_padded_output_is_not_a_checksum() {
        for value in ["=QUI=", "=QQ=="] {
            let text = format!(
                "Deployment\nOK\n{value}\nA PGP key ends with -----END PGP PRIVATE KEY BLOCK----- here."
            );
            let expected = format!("Deployment\nOK\n{value}\nA PGP key ends with [redacted] here.");
            assert_eq!(crate::redact::redact(&text), expected);
        }
    }

    /// A remote node's model call carries the node's text in its message
    /// id and model: a model is redacted as text; a message id that held a
    /// credential becomes a digest of itself, the cost fold's key: the
    /// same call the same key, two calls two keys, no credential kept. A
    /// message id without one is left as it is.
    #[test]
    fn a_model_calls_message_id_and_model_are_redacted() {
        let redacted = |message_id: &str, model: &str| {
            let mut usage = EventKind::ModelUsage {
                message_id: message_id.to_string(),
                model: model.to_string(),
                at_ms: 1,
                input_tokens: 1,
                output_tokens: 1,
                cache_write_tokens: 0,
                cache_read_tokens: 0,
            };
            redact_event(&mut usage);
            let EventKind::ModelUsage {
                message_id, model, ..
            } = usage
            else {
                panic!("still a model call");
            };
            (message_id, model)
        };
        let first = "msg ghp_0123456789abcdefghij012345";
        let second = "msg ghp_9876543210abcdefghij012345";
        let (key, model) = redacted(first, "opus sk-ant-secret1234567890abcdef");
        assert!(
            !model.contains("sk-ant-secret") && model.contains(REDACTED),
            "{model}"
        );
        assert!(!key.contains("ghp_"), "{key}");
        assert!(key.starts_with(&format!("{REDACTED}:sha256:")), "{key}");
        assert_eq!(key.len(), REDACTED.len() + ":sha256:".len() + 32);
        assert_eq!(
            redacted(first, "opus").0,
            key,
            "the same call, the same key"
        );
        assert_ne!(redacted(second, "opus").0, key, "two calls, two keys");
        assert_eq!(redacted("msg_01", "opus").0, "msg_01", "nothing to redact");

        // A plain message id written as the credential call's key is kept
        // apart from it: never the same cost row.
        let (literal, _) = redacted(&key, "opus");
        assert!(literal.starts_with("literal:sha256:"), "{literal}");
        assert_ne!(literal, key);
        assert_eq!(
            redacted(&key, "opus").0,
            literal,
            "the same text, the same key"
        );
        assert_ne!(
            redacted(&literal, "opus").0,
            literal,
            "a literal of a literal"
        );
        assert_eq!(super::safe_key(&key), literal);
    }

    /// #362 gap 1: a removed key in `git diff`/`git show`/`git log -p` keeps
    /// one glued `-` gutter on every row and marker line. The dash is peeled
    /// as a gutter so `-<base64>` is a row; a Markdown bullet (`- `) and
    /// `--flag` are not. All key material is the deterministic hash-derived
    /// `fake_rows`, never a real key.
    #[test]
    fn issue_362_diff_removed_pem_rows_are_redacted_with_or_without_markers() {
        let r = REDACTED;
        // The issue's 2048-bit RSA shape: 24 full 64-char rows and one
        // 52-char padded last row.
        let rows = fake_rows(1190, 64);
        assert_eq!(rows.len(), 25);
        assert!(rows[..24].iter().all(|row| row.len() == 64));
        assert_eq!(rows[24].len(), 52);
        // The markerless middle below relies on the both-cases stray rule;
        // the fixed hash stream gives every full row both cases.
        assert!(rows[..24].iter().all(|row| {
            row.bytes().any(|byte| byte.is_ascii_uppercase())
                && row.bytes().any(|byte| byte.is_ascii_lowercase())
        }));
        let (begin, end) = markers("RSA PRIVATE KEY");
        let removed: Vec<String> = rows.iter().map(|row| format!("-{row}")).collect();

        // END shown alone with BEGIN scrolled away: the short last row and
        // the END line's own diff dash fold into one cut over the fragment.
        let mut end_lines = removed.clone();
        end_lines.push(format!("-{end}"));
        let end_alone = end_lines.join("\n");
        assert_eq!(redact(&end_alone), r);

        // The same END-alone view behind every terminal gutter the rule knows.
        let end_refs: Vec<&str> = end_lines.iter().map(String::as_str).collect();
        for (name, gutter) in GUTTERS {
            let shown = screen(gutter, 98, &end_refs).join("\n");
            let out = redact(&shown);
            for row in &rows {
                assert!(!out.contains(row), "END-alone diff behind {name}: {out:?}");
            }
            assert!(out.contains(r), "END-alone diff behind {name}: {out:?}");
            assert!(!out.contains("END RSA PRIVATE KEY"), "{name}: {out:?}");
        }

        // Inside a real diff hunk with its headers and a following shell
        // line: the hunk text survives and the whole key fragment is one cut.
        let header = "diff --git a/key.pem b/key.pem\n--- a/key.pem\n+++ b/key.pem\n\
                       @@ -1,25 +0,0 @@";
        let with_hunk = format!("{header}\n{end_alone}\n$ git status");
        assert_eq!(redact(&with_hunk), format!("{header}\n{r}\n$ git status"));

        // BEGIN shown alone with the removed rows below: the BEGIN line's one
        // diff dash is its gutter and stays glued before the redaction.
        let mut begin_lines = vec![format!("-{begin}")];
        begin_lines.extend(removed.iter().cloned());
        let begin_alone = format!("{}\n$ next", begin_lines.join("\n"));
        let out = redact(&begin_alone);
        for row in &rows {
            assert!(!out.contains(row), "BEGIN-alone diff: {out:?}");
        }
        assert_eq!(out, format!("-{r}\n$ next"));

        // A markerless middle read of 24 full removed rows goes through the
        // long-row rule once the glued diff dash is peeled.
        let middle = format!("@@ -10,24 +10,0 @@\n{}", removed[..24].join("\n"));
        assert_eq!(
            redact(&middle),
            format!("@@ -10,24 +10,0 @@\n{}", vec![r; 24].join("\n"))
        );
    }

    /// #362 gaps 2 and 3: a lone `BEGIN` whose read stops before `END`, with
    /// OpenPGP armor headers (`Version:`/`Comment:`) or legacy encrypted PEM
    /// headers (`Proc-Type:`/`DEK-Info:`) and the blank line closing them.
    /// The prelude is stepped over and folds into the body's cut, so the
    /// short last row no longer leaks. Rows are hash-derived fakes only.
    #[test]
    fn issue_362_lone_begin_armor_prelude_is_stepped_over_to_the_body() {
        let r = REDACTED;
        // 121 bytes: rows of 64, 64 and a 36-char padded last row.
        let rows = fake_rows(121, 64);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].len(), 36);
        let body = rows.join("\n");
        let pgp_begin = markers("PGP PRIVATE KEY BLOCK").0;
        let rsa_begin = markers("RSA PRIVATE KEY").0;
        let pgp_headers = "Version: OpenPGP.js v4.10.10\nComment: synthetic hash-derived probe";
        let rsa_headers =
            "Proc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0123456789ABCDEF0123456789ABCDEF";

        // Gap 2: OpenPGP headers plus the blank; a bare blank line alone;
        // Gap 3: legacy encrypted RSA headers plus the blank.
        let cases = [
            format!("{pgp_begin}\n{pgp_headers}\n\n{body}"),
            format!("{pgp_begin}\n\n{body}"),
            format!("{rsa_begin}\n{rsa_headers}\n\n{body}"),
        ];
        for text in &cases {
            assert_eq!(redact(text.as_str()), r, "armor prelude case: {text:?}");
            for row in &rows {
                assert!(!redact(text.as_str()).contains(row), "row leaked: {text:?}");
            }
        }

        // The encrypted RSA shape behind every known terminal gutter too.
        let encrypted = &cases[2];
        let lines: Vec<&str> = encrypted.split('\n').collect();
        for (name, gutter) in GUTTERS {
            let shown = screen(gutter, 98, &lines).join("\n");
            let out = redact(&shown);
            for row in &rows {
                assert!(
                    !out.contains(row),
                    "encrypted prelude behind {name}: {out:?}"
                );
            }
            assert!(out.contains(r), "encrypted prelude behind {name}: {out:?}");
            assert!(!out.contains("Proc-Type"), "{name}: {out:?}");
            assert!(!out.contains("DEK-Info"), "{name}: {out:?}");
        }
    }

    /// #362 negative bounds: peeling one glued diff dash must not turn ordinary
    /// Markdown bullets, ordinary diff prose, short dash tokens or header
    /// prose into keys; and a header block without its closing blank is not a
    /// stepped-over prelude.
    #[test]
    fn issue_362_ordinary_dash_lines_and_non_key_prose_are_not_redacted() {
        // A Markdown bullet list: each dash is followed by a space, so it is
        // not a glued diff gutter and no line is key-shaped.
        let markdown = "# Release notes\n- fix the typo in the README\n- update the parser tests\n- ship it on Friday\n- see https://example.com/docs";
        assert_eq!(redact(markdown), markdown);

        // An ordinary unified-diff hunk of prose: removed and added lines
        // carry words rather than base64 rows, and the hunk headers are short.
        let diff_prose = "--- a/README.md\n+++ b/README.md\n@@ -12,4 +12,5 @@\n# Spawn\n-old wording that is ordinary prose\n+new wording that is ordinary prose\n a context line with words";
        assert_eq!(redact(diff_prose), diff_prose);

        // Short glued dash tokens, a git command and a long option are not
        // base64 key rows.
        for line in ["-abc123", "-hello-world", "git log -p -3", "--dry-run"] {
            assert_eq!(redact(line), line, "ordinary dash line: {line:?}");
        }

        // Armor-header-shaped prose with no BEGIN marker is untouched: the
        // prelude walker runs only after a real marker.
        let headers_only = "Version: 1.2.3\nComment: release notes\n\nNothing key-like here.";
        assert_eq!(redact(headers_only), headers_only);

        // A lone BEGIN followed by header-like lines but no blank separator is
        // a malformed prelude: only the marker goes, the prose stays.
        let (begin, _) = markers("RSA PRIVATE KEY");
        let malformed = format!("{begin}\nVersion: not an armor block\njust prose");
        assert_eq!(
            redact(&malformed),
            format!("{REDACTED}\nVersion: not an armor block\njust prose")
        );
    }

    #[test]
    fn a_completed_tools_output_preview_is_redacted() {
        let mut completed = EventKind::ToolCompleted {
            tool_use_id: "tool_1".to_string(),
            duration_ms: Some(12),
            output_preview: Some(
                "Authorization: Bearer topsecret_token_123456\nPGPASSWORD=s3cret_pw\nsk-0123456789abcdefghij"
                    .to_string(),
            ),
        };
        redact_event(&mut completed);
        let EventKind::ToolCompleted {
            output_preview: Some(preview),
            ..
        } = completed
        else {
            panic!("still ToolCompleted");
        };
        assert!(!preview.contains("topsecret_token_123456"), "{preview}");
        assert!(!preview.contains("s3cret_pw"), "{preview}");
        assert!(!preview.contains("sk-0123456789abcdefghij"), "{preview}");
        assert!(preview.contains(REDACTED), "{preview}");
    }

    // --- Independent contract acceptance suite for PR #443 / issue #437 ---
    //
    // QA-authored against the #437 contract, independently of the fix: the
    // leading all-letter-word scheme skip in `headers()` is restricted to
    // the two RFC 7235 authorization headers (`Authorization`,
    // `Proxy-Authorization`). On every other credential header
    // (`X-Api-Key`, `PRIVATE-TOKEN`, `X-Auth-Token`, `X-Client-Secret`,
    // `X-Db-Password`, `Cookie`) the first value token is the secret itself
    // and must be masked whole — never kept as a fake scheme word.

    /// Assert none of the raw secret tokens survives as a *standalone* value
    /// token in a redacted rendering. Matching is boundary-aware: a token that
    /// only occurs inside a larger preserved word (e.g. the placeholder
    /// `word` inside the header name `Password`) is not the leaked credential;
    /// the exact-rendering pins in each test carry the primary contract.
    fn qa_443_assert_absent(rendered: &str, tokens: &[&str], label: &str) {
        let bytes = rendered.as_bytes();
        let is_word_byte = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'-';
        for &token in tokens {
            let needle = token.as_bytes();
            let mut search_from = 0;
            while let Some(rel) = bytes[search_from..]
                .windows(needle.len())
                .position(|window| window == needle)
            {
                let at = search_from + rel;
                let before_ok = at.checked_sub(1).is_none_or(|i| !is_word_byte(bytes[i]));
                let after_ok = bytes
                    .get(at + needle.len())
                    .is_none_or(|&c| !is_word_byte(c));
                assert!(
                    !(before_ok && after_ok),
                    "{label}: raw credential token {token:?} survived as a standalone value: {rendered:?}"
                );
                search_from = at + 1;
            }
        }
    }

    /// R2 classification contract: the header decision site matches one
    /// closed ADT, [`super::CredentialHeader`], returned by
    /// [`super::classify_credential_header`]. The two RFC 7235
    /// authorization headers, in any case, are `SchemeCarrying` (their
    /// leading all-letter word is a preserved scheme); `Cookie` and every
    /// `*-token`/`*-key`/`*-secret`/`*-password` name, in any case, are
    /// `BareValue` (the value is secret from its first token); ordinary
    /// headers classify as `None`. This rewrites the frozen R1 byte-predicate
    /// pin (`qa_443_authorization_header_predicate_matches_only_the_two_headers`)
    /// against the ADT the R2 `headers()` site actually matches on.
    #[test]
    fn qa_443_r2_classify_credential_header_reports_closed_shapes() {
        for name in [
            "Authorization",
            "authorization",
            "AUTHORIZATION",
            "Proxy-Authorization",
            "proxy-authorization",
            "PROXY-AUTHORIZATION",
        ] {
            assert!(
                matches!(
                    super::classify_credential_header(name),
                    Some(super::CredentialHeader::SchemeCarrying)
                ),
                "{name:?} must classify SchemeCarrying"
            );
        }
        for name in [
            "Cookie",
            "cookie",
            "COOKIE",
            "X-Api-Key",
            "x-api-key",
            "X-API-KEY",
            // The suffix matcher is byte-suffix based, so shorter names that
            // still end in `-key`/`-token` etc. are credential headers too.
            "Api-Key",
            "X-Key",
            "PRIVATE-TOKEN",
            "private-token",
            "X-Auth-Token",
            "X-Foo-Token",
            "X-Client-Secret",
            "x-client-secret",
            "X-Db-Password",
            "X-Qux-Password",
        ] {
            assert!(
                matches!(
                    super::classify_credential_header(name),
                    Some(super::CredentialHeader::BareValue)
                ),
                "{name:?} must classify BareValue"
            );
        }
        for name in [
            "Content-Type",
            "content-length",
            "X-Custom-Header",
            // Not the exact `authorization` name and no credential suffix.
            "Authorizationish",
            "Not-Authorization",
            // Bare words without the required `-` suffix are ordinary names.
            "Token",
            "Key",
            "Secret",
            "Password",
        ] {
            assert!(
                super::classify_credential_header(name).is_none(),
                "{name:?} must classify as an ordinary header (None)"
            );
        }
    }

    /// #437 + #443 R2 core contract for `CredentialHeader::BareValue`
    /// headers (everything except `Authorization`/`Proxy-Authorization`):
    /// the value is secret from its first token. Under the R2 fail-closed
    /// contract (`acd95438`), when the first value token is ASCII
    /// all-letter and is followed by a horizontal space and a second value
    /// token, BOTH tokens collapse into a single `[redacted]` marker so
    /// the scheme-shaped first word cannot be mistaken for a preserved
    /// auth scheme and leave the real second token raw (the Mac Fable R1
    /// P1 leak). Exact renderings are the regression guard; every case is
    /// also strict idempotent.
    #[test]
    fn qa_443_non_authorization_headers_mask_the_all_letter_first_token() {
        let r = REDACTED;
        // (input, exact expected rendering after the whole redactor pipeline,
        //  raw tokens that must never survive as standalone words)
        let cases: &[(&str, String, &[&str])] = &[
            (
                "X-Api-Key: lettersonly more",
                format!("X-Api-Key: {r}"),
                &["lettersonly", "more"],
            ),
            (
                "PRIVATE-TOKEN: alpha beta",
                format!("PRIVATE-TOKEN: {r}"),
                &["alpha", "beta"],
            ),
            (
                "X-Auth-Token: word rest",
                format!("X-Auth-Token: {r}"),
                &["word", "rest"],
            ),
            (
                "X-Client-Secret: word rest",
                format!("X-Client-Secret: {r}"),
                &["word", "rest"],
            ),
            (
                "X-Db-Password: word rest",
                format!("X-Db-Password: {r}"),
                &["word", "rest"],
            ),
            // A real cookie is `name=value`; the header pass masks the whole
            // `session=lettersonly` value span (the `=` is not a stop and the
            // first token is not all-letters because of the `=`).
            (
                "Cookie: session=lettersonly",
                format!("Cookie: {r}"),
                &["lettersonly"],
            ),
            // A multi-pair cookie: the session credential goes; the unrelated
            // tracking pair is ordinary text and stays.
            (
                "Cookie: session=lettersonly; tracking=zzz",
                format!("Cookie: {r}; tracking=zzz"),
                &["lettersonly"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, expected, "R2 exact rendering for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_443 r2 bare-value header");
            assert!(
                once.contains(REDACTED),
                "a marker is expected for {input:?}"
            );
            assert_eq!(redact(&once), once, "strict idempotency for {input:?}");
        }

        // The literal issue #437 report string, inside a curl `-H` wrapper as
        // the review encountered it. R2 collapses `lettersonly more` into one
        // marker; the wrapping quotes and the URL survive.
        let curl = "curl -H 'X-Api-Key: lettersonly more' https://api.example/v1";
        let got = redact(curl);
        assert_eq!(
            got,
            format!("curl -H 'X-Api-Key: {r}' https://api.example/v1")
        );
        qa_443_assert_absent(&got, &["lettersonly", "more"], "qa_443 issue-437 curl R2");
        assert_eq!(redact(&got), got, "idempotent curl wrapper");

        // Quote boundaries: the opening quote is stepped over into the
        // preserved prefix and the closing quote is a value stop, so a
        // quoted two-token value collapses to one marker BETWEEN the
        // preserved quotes (double and single quoting).
        let quoted_double = r#"X-Api-Key: "lettersonly more""#;
        let got = redact(quoted_double);
        assert_eq!(got, format!("X-Api-Key: \"{r}\""), "double-quoted value");
        qa_443_assert_absent(&got, &["lettersonly", "more"], "qa_443 quoted header");
        assert_eq!(redact(&got), got, "idempotent double-quoted header");

        let quoted_single = "X-Api-Key: 'lettersonly more'";
        let got = redact(quoted_single);
        assert_eq!(got, format!("X-Api-Key: '{r}'"), "single-quoted value");
        qa_443_assert_absent(&got, &["lettersonly", "more"], "qa_443 single-quoted");
        assert_eq!(redact(&got), got, "idempotent single-quoted header");

        // A quoted lone all-letter token is the whole secret and masks whole
        // between its quotes; the unquoted single-token shape does the same.
        let quoted_lone = r#"X-Api-Key: "lettersonly""#;
        let got = redact(quoted_lone);
        assert_eq!(got, format!("X-Api-Key: \"{r}\""), "quoted lone token");
        assert!(got.contains(REDACTED), "quoted lone masks: {got:?}");
        assert_eq!(redact(&got), got, "idempotent quoted lone token");

        let lone = "X-Api-Key: lettersonly";
        let once = redact(lone);
        assert_eq!(once, format!("X-Api-Key: {r}"), "lone unquoted token");
        assert_eq!(redact(&once), once, "lone token idempotent");
        assert_eq!(redact(&redact(lone)), once, "lone token fixed point");
    }

    /// #437 counterpart contract: the two standard authorization headers keep
    /// their leading scheme word (`Bearer`, `Basic`, a custom `token`, a raw
    /// single token) and mask only the credential. Header names and scheme
    /// words are matched case-insensitively and their original casing is
    /// preserved. A lone all-letter value with no following token is the
    /// credential even on `Authorization` (the scheme skip needs a space and
    /// a further value). Every case is strict idempotent.
    #[test]
    fn qa_443_authorization_headers_preserve_scheme_and_mask_credential() {
        let r = REDACTED;
        let cases: &[(&str, String, &[&str])] = &[
            (
                "Authorization: Bearer 0123456789abcdef0123",
                format!("Authorization: Bearer {r}"),
                &["0123456789abcdef0123"],
            ),
            (
                "Authorization: Basic YWxpY2U6aHVudGVyMg==",
                format!("Authorization: Basic {r}"),
                &["YWxpY2U6aHVudGVyMg==", "aHVudGVy"],
            ),
            (
                "Authorization: token 0123456789abcdef0123",
                format!("Authorization: token {r}"),
                &["0123456789abcdef0123"],
            ),
            (
                "Proxy-Authorization: Basic dTpw",
                format!("Proxy-Authorization: Basic {r}"),
                &["dTpw"],
            ),
            // Lowercase header names still resolve to the auth headers.
            (
                "authorization: Basic dTpw",
                format!("authorization: Basic {r}"),
                &["dTpw"],
            ),
            (
                "proxy-authorization: Basic dTpw",
                format!("proxy-authorization: Basic {r}"),
                &["dTpw"],
            ),
            // A lowercase scheme word is skipped and preserved as written.
            (
                "authorization: basic dTpw",
                format!("authorization: basic {r}"),
                &["dTpw"],
            ),
            // A single all-letter token with no second value token is a raw
            // credential, not a scheme.
            (
                "Authorization: lettersonly",
                format!("Authorization: {r}"),
                &["lettersonly"],
            ),
            // A raw mixed-case token with no scheme word.
            (
                "Authorization: s3cr3tR4wT0k3n",
                format!("Authorization: {r}"),
                &["s3cr3tR4wT0k3n"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, expected, "exact rendering for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_443 authorization header");
            assert_eq!(redact(&once), once, "strict idempotency for {input:?}");
        }

        // Real curl wrappers keep quoting and the URL; the scheme word stays.
        assert_eq!(
            redact("curl -H 'Authorization: token 0123456789abcdef0123' https://x"),
            format!("curl -H 'Authorization: token {r}' https://x")
        );
        assert_eq!(
            redact("curl -H 'Proxy-Authorization: Basic dTpw' https://x"),
            format!("curl -H 'Proxy-Authorization: Basic {r}' https://x")
        );
        // The Bearer shape is also covered by the dedicated bearer pass; the
        // scheme survives and the token body is gone.
        let bearer = redact("Authorization: Bearer ghp_0123456789abcdefABCDEF0123");
        assert_eq!(bearer, format!("Authorization: Bearer {r}"));
        qa_443_assert_absent(
            &bearer,
            &["ghp_", "0123456789abcdefABCDEF0123"],
            "qa_443 bearer+ghp",
        );
        assert_eq!(redact(&bearer), bearer);
    }

    /// A mixed document combining the #437 non-auth headers with the #436
    /// transcript shapes (a `--password=` flag and a prefixed key) redacts
    /// every span in one pass and is stable under a second pass.
    #[test]
    fn qa_443_mixed_header_and_flag_document_is_fully_redacted_and_idempotent() {
        let doc = "header probe\n\
                   X-Api-Key: lettersonly more\n\
                   Authorization: Bearer 0123456789abcdef0123\n\
                   deploy --password=qaSecretPass123 now\n\
                   token ghp_0123456789abcdefABCDEF0123 seen\n";
        let once = redact(doc);
        qa_443_assert_absent(
            &once,
            &[
                "lettersonly",
                "0123456789abcdef0123",
                "qaSecretPass123",
                "ghp_0123456789abcdefABCDEF0123",
                "0123456789abcdefABCDEF0123",
            ],
            "qa_443 mixed document",
        );
        assert!(once.contains(
            "X-Api-Key: [redacted]\n\
             Authorization: Bearer [redacted]"
        ));
        // R2 collapses `lettersonly more` into the single header marker; the
        // old R1 one-token rendering with a surviving ` more` is gone.
        assert!(!once.contains("lettersonly"));
        assert!(!once.contains("X-Api-Key: [redacted] more"));
        assert!(once.contains("Authorization: Bearer [redacted]"));
        assert!(once.contains("--password=[redacted]"));
        assert!(once.contains("token [redacted] seen"));
        // Ordinary prose and line structure survive.
        assert!(once.contains("header probe\n"));
        assert!(once.contains("deploy "));
        assert!(once.contains(" now\n"));
        assert_eq!(redact(&once), once, "the whole document is idempotent");
    }

    // --- Independent QA R2 acceptance: Mac Fable Round-1 P1 regressions ---
    //
    // The R2 production fix (`acd95438`) unified the header decision onto
    // `CredentialHeader::{SchemeCarrying, BareValue}` and made a BareValue
    // header collapse an all-letter first token TOGETHER with the following
    // token into one marker. The tests below pin the three exact P1 leak
    // reports the Mac Fable CR found, the boundary edges the R2 contract
    // names (mixed first token, LF vs TAB, quotes, lone token, three-token
    // span), and the SchemeCarrying contrast. Every case is pinned to its
    // exact whole-pipeline rendering and to strict
    // `redact(redact(s)) == redact(s)` idempotency.

    /// The three Mac Fable R1 P1 cases: a scheme-shaped all-letter first
    /// token on a NON-authorization credential header must not leave the
    /// real second token raw — both tokens collapse into one marker.
    #[test]
    fn qa_443_r2_mac_fable_p1_three_bare_header_leaks_collapse() {
        let r = REDACTED;
        // (input, exact expected rendering, raw fragments that must vanish)
        let cases: &[(&str, String, &[&str])] = &[
            (
                "PRIVATE-TOKEN: Basic dXNlcjpwYXNz",
                format!("PRIVATE-TOKEN: {r}"),
                &["Basic", "dXNlcjpwYXNz"],
            ),
            (
                "X-Api-Key: Token 0123456789abcdef0123",
                format!("X-Api-Key: {r}"),
                &["Token", "0123456789abcdef0123"],
            ),
            (
                "X-Auth-Token: Bearer abc123",
                format!("X-Auth-Token: {r}"),
                &["Bearer", "abc123"],
            ),
        ];
        for case in cases {
            let input = case.0;
            let expected = &case.1;
            let secrets = case.2;
            let once = redact(input);
            assert_eq!(&once, expected, "P1 exact rendering for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_443 r2 Mac Fable P1");
            assert_eq!(redact(&once), once, "P1 idempotency for {input:?}");
            assert_eq!(
                redact(&redact(input)),
                once,
                "P1 strict fixed point for {input:?}"
            );
        }

        // The same three shapes inside real curl `-H` wrappers: the quoting
        // and the URL survive; the whole two-token value collapses.
        let curls: &[(&str, String, &[&str])] = &[
            (
                "curl -H 'PRIVATE-TOKEN: Basic dXNlcjpwYXNz' https://api.example/v1",
                format!("curl -H 'PRIVATE-TOKEN: {r}' https://api.example/v1"),
                &["Basic", "dXNlcjpwYXNz"],
            ),
            (
                "curl -H \"X-Api-Key: Token 0123456789abcdef0123\" https://api.example/v1",
                format!("curl -H \"X-Api-Key: {r}\" https://api.example/v1"),
                &["Token", "0123456789abcdef0123"],
            ),
            (
                "curl -H 'X-Auth-Token: Bearer abc123' https://api.example/v1",
                format!("curl -H 'X-Auth-Token: {r}' https://api.example/v1"),
                &["Bearer", "abc123"],
            ),
        ];
        for case in curls {
            let input = case.0;
            let expected = &case.1;
            let secrets = case.2;
            let once = redact(input);
            assert_eq!(&once, expected, "P1 curl exact rendering for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_443 r2 P1 curl wrapper");
            assert_eq!(redact(&once), once, "P1 curl idempotency for {input:?}");
        }
    }

    /// R2 boundary edges: a MIXED alphanumeric first token fails the
    /// all-letter gate, so only that first token is masked and the following
    /// word survives (the R1 one-token span); an LF byte is not a horizontal
    /// space and stops the extension; TAB is a horizontal space and extends
    /// it; quote bytes are stops that stay around the marker; a lone token
    /// masks whole; a three-token value collapses exactly the first two;
    /// and an already-redacted rendering is a fixed point.
    #[test]
    fn qa_443_r2_bare_value_boundaries_quotes_and_fixed_point() {
        let r = REDACTED;

        // Mixed alphanumeric first token (`abc123xyz`): not all letters, so
        // the R1 first-token-only span is kept and `more` survives.
        let mixed = "X-Api-Key: abc123xyz more";
        let got = redact(mixed);
        assert_eq!(got, format!("X-Api-Key: {r} more"));
        qa_443_assert_absent(&got, &["abc123xyz"], "r2 mixed first token");
        assert!(got.contains(" more"), "second prose token stays: {got:?}");
        assert_eq!(redact(&got), got, "mixed-case idempotency");

        // Newline boundary: LF is never the horizontal space that extends
        // the collapse, so only `lettersonly` goes and the next paragraph
        // (including its newline) survives byte-for-byte.
        let newline_case = "X-Api-Key: lettersonly\nNext paragraph";
        let got = redact(newline_case);
        assert_eq!(got, format!("X-Api-Key: {r}\nNext paragraph"));
        qa_443_assert_absent(&got, &["lettersonly"], "r2 LF boundary");
        assert!(
            got.contains("\nNext paragraph"),
            "LF paragraph survives: {got:?}"
        );
        assert_eq!(redact(&got), got, "LF-boundary idempotency");

        // TAB is a horizontal space (`' '`/`'\t'`): the collapse extends
        // through the second token even with a tab separator.
        let tab_case = "X-Api-Key: Token\t0123456789abcdef0123";
        let got = redact(tab_case);
        assert_eq!(got, format!("X-Api-Key: {r}"));
        qa_443_assert_absent(&got, &["Token", "0123456789abcdef0123"], "r2 TAB boundary");
        assert_eq!(redact(&got), got, "TAB-boundary idempotency");

        // Quote boundaries: quotes are value stops and are preserved around
        // the single marker; both tokens inside the quotes collapse.
        let quoted_cases: &[(&str, String)] = &[
            (
                r#"X-Api-Key: "lettersonly more""#,
                format!("X-Api-Key: \"{r}\""),
            ),
            ("X-Api-Key: 'lettersonly more'", format!("X-Api-Key: '{r}'")),
            (r#"X-Api-Key: "lettersonly""#, format!("X-Api-Key: \"{r}\"")),
            ("X-Api-Key: 'lettersonly'", format!("X-Api-Key: '{r}'")),
        ];
        for (input, expected) in quoted_cases {
            let got = redact(input);
            assert_eq!(&got, expected, "quote boundary rendering for {input:?}");
            qa_443_assert_absent(&got, &["lettersonly", "more"], "r2 quote boundary");
            assert_eq!(redact(&got), got, "quote idempotency for {input:?}");
        }

        // Lone unquoted all-letter token with no second token masks whole.
        let lone = "X-Api-Key: lettersonly";
        let once = redact(lone);
        assert_eq!(once, format!("X-Api-Key: {r}"));
        assert_eq!(redact(&once), once, "lone-token idempotency");
        assert_eq!(redact(&redact(lone)), once, "lone-token fixed point");

        // Three tokens: the R2 extension reaches exactly the SECOND token's
        // end; a third token remains ordinary value prose (no over-collapse).
        let three = "X-Api-Key: lettersonly more rest";
        let got = redact(three);
        assert_eq!(got, format!("X-Api-Key: {r} rest"));
        qa_443_assert_absent(&got, &["lettersonly", "more"], "r2 three-token span");
        assert!(got.contains(" rest"), "third token survives: {got:?}");
        assert_eq!(redact(&got), got, "three-token idempotency");

        // An already-redacted BareValue rendering with a trailing word is
        // untouched by another pass (the marker span equals REDACTED).
        let already = format!("X-Api-Key: {r} rest");
        assert_eq!(redact(&already), already, "already-redacted stable");
    }

    /// The ADT split is load-bearing: the SAME `Basic <cred>` /
    /// `Bearer <token>` shape on `Authorization` / `Proxy-Authorization`
    /// keeps the scheme word (`SchemeCarrying`), while on a BareValue header
    /// the scheme-shaped word is the first secret token and collapses with
    /// the credential. This contrast is exactly why the three P1 strings
    /// leak on non-auth headers but not on the two standard auth headers.
    #[test]
    fn qa_443_r2_scheme_carrying_headers_preserve_scheme_word_contrast() {
        let r = REDACTED;
        let scheme_cases: &[(&str, String, &[&str])] = &[
            (
                "Authorization: Basic dXNlcjpwYXNz",
                format!("Authorization: Basic {r}"),
                &["dXNlcjpwYXNz"],
            ),
            (
                "Proxy-Authorization: Basic dXNlcjpwYXNz",
                format!("Proxy-Authorization: Basic {r}"),
                &["dXNlcjpwYXNz"],
            ),
            // A long Bearer token is also consumed by the dedicated bearer
            // pass first; the scheme word still survives either way.
            (
                "Authorization: Bearer abc12345",
                format!("Authorization: Bearer {r}"),
                &["abc12345"],
            ),
            // A short Bearer token (below the bearer pass's 8-char floor) is
            // masked by the header pass's SchemeCarrying scheme skip.
            (
                "Proxy-Authorization: Bearer abc123",
                format!("Proxy-Authorization: Bearer {r}"),
                &["abc123"],
            ),
            // Case-insensitive header/scheme matching preserves original case.
            (
                "authorization: basic dXNlcjpwYXNz",
                format!("authorization: basic {r}"),
                &["dXNlcjpwYXNz"],
            ),
        ];
        for case in scheme_cases {
            let input = case.0;
            let expected = &case.1;
            let secrets = case.2;
            let once = redact(input);
            assert_eq!(&once, expected, "SchemeCarrying exact for {input:?}");
            let scheme_word = input
                .split_once(':')
                .map(|(_, value)| value.trim_start())
                .and_then(|value| value.split_whitespace().next())
                .unwrap_or("");
            assert!(
                !scheme_word.is_empty() && once.contains(scheme_word),
                "scheme word {scheme_word:?} must be preserved in {once:?}"
            );
            qa_443_assert_absent(&once, secrets, "qa_443 r2 SchemeCarrying");
            assert_eq!(redact(&once), once, "SchemeCarrying idempotency");
        }

        // The identical value shapes on BareValue headers collapse the
        // scheme-shaped word TOO — the contrast half of the ADT.
        let bare_contrast: &[(&str, &str)] = &[
            (
                "PRIVATE-TOKEN: Basic dXNlcjpwYXNz",
                "PRIVATE-TOKEN: [redacted]",
            ),
            ("X-Auth-Token: Bearer abc123", "X-Auth-Token: [redacted]"),
        ];
        for (input, expected) in bare_contrast {
            let once = redact(input);
            assert_eq!(once, *expected, "BareValue contrast exact for {input:?}");
            assert!(
                !once.contains("Basic") && !once.contains("Bearer"),
                "the scheme-shaped first token must collapse on a BareValue header: {once:?}"
            );
            qa_443_assert_absent(
                &once,
                if input.contains("Basic") {
                    &["Basic", "dXNlcjpwYXNz"]
                } else {
                    &["Bearer", "abc123"]
                },
                "qa_443 r2 BareValue contrast",
            );
            assert_eq!(redact(&once), once, "BareValue contrast idempotency");
        }
    }

    // ===================================================================
    // Independent QA Round-3 acceptance for PR #443, pinned production
    // head dd3c49f2. Written from the R3 QA work-order contract by the
    // independent tester (author/tester separation); these are additive
    // `#[cfg(test)]` tests only. The exact table pins every R2-P1 / R3
    // closure case to its whole-pipeline rendering and to the strict
    // fixed point `redact(redact(s)) == redact(s)`; the classifier test
    // verifies the single closed classifier across `&str` / `&[u8]` /
    // owned bytes; the glued `Authorization:Basic <cred>` family is the
    // R3 adversarial contract that must never leave the Basic token raw.
    // ===================================================================

    /// The eleven R3 contract cases whose work-order arrow pins an exact
    /// whole-pipeline rendering. Each case is checked for the exact output,
    /// boundary-aware absence of its raw secret tokens, presence of a
    /// marker, and strict double-redaction idempotency.
    #[test]
    fn qa_r3_contract_exact_renderings_and_fixed_point() {
        // (input, exact expected rendering after the full redactor pipeline,
        //  raw tokens that must never survive as standalone values)
        let cases: &[(&str, &str, &[&str])] = &[
            // R2 P1 CLI combination: the header-shaped `--api-key=word`
            // assignment is masked by the header scan; the R3 `-` guard
            // stops the BareValue span before `--password`, which the flags
            // pass then masks (the `hunter2` P1 leak is closed).
            (
                "mycli --api-key=word --password hunter2",
                "mycli --api-key=[redacted] --password [redacted]",
                &["word", "hunter2"],
            ),
            // `curl --api-key=demo -u admin:hunter2 https://x`: the
            // `--api-key` value collapses at the `-u` flag guard; the
            // `-u user:pass` flag keeps `admin` and masks `hunter2`.
            (
                "curl --api-key=demo -u admin:hunter2 https://x",
                "curl --api-key=[redacted] -u admin:[redacted] https://x",
                &["demo", "hunter2"],
            ),
            // The R3 headline leak: the R2 over-collapse swallowed the
            // following `Authorization:` marker and stranded the Basic
            // credential. The spaced Authorization header is
            // SchemeCarrying: its `Basic` scheme word survives and only the
            // base64 token is masked.
            (
                "X-Api-Key: demo Authorization: Basic dXNlcjpwYXNz",
                "X-Api-Key: [redacted] Authorization: Basic [redacted]",
                &["demo", "dXNlcjpwYXNz"],
            ),
            // A following `Bearer` marker whose token is at/above the
            // bearer pass floor is consumed by that pass first; the
            // preceding X-Api-Key value collapses to one marker and the
            // `Bearer` scheme word is preserved.
            (
                "X-Api-Key: demo Bearer abc12345",
                "X-Api-Key: [redacted] Bearer [redacted]",
                &["demo", "abc12345"],
            ),
            // P2-1: TWO horizontal spaces after the all-letter first token
            // are all skipped, so the BareValue collapse still reaches the
            // second token (`Bearer` + short `abc123` collapse together).
            (
                "X-Api-Key: Bearer  abc123",
                "X-Api-Key: [redacted]",
                &["Bearer", "abc123"],
            ),
            // P2-1: a TAB is a horizontal space and extends the collapse.
            (
                "X-Api-Key: Token\t0123456789abcdef0123",
                "X-Api-Key: [redacted]",
                &["Token", "0123456789abcdef0123"],
            ),
            // P2-2: a stop byte (`;`) after a separating space is not part
            // of the collapsed span; the separating space and `;x` survive
            // byte-for-byte (`X-Api-Key: [redacted] ;x`).
            ("X-Api-Key: word ;x", "X-Api-Key: [redacted] ;x", &["word"]),
            // Trailing base64 padding `==` on the second token must still
            // collapse: the trailing-`=` `name=` marker guard must not
            // classify padded base64 as a credential header name.
            (
                "PRIVATE-TOKEN: Basic YWRtaW46cGFzcw==",
                "PRIVATE-TOKEN: [redacted]",
                &["Basic", "YWRtaW46cGFzcw==", "YWRtaW46cGFzcw"],
            ),
            // Existing R1 P1 shapes re-pinned independently at R3 head.
            (
                "PRIVATE-TOKEN: Basic dXNlcjpwYXNz",
                "PRIVATE-TOKEN: [redacted]",
                &["Basic", "dXNlcjpwYXNz"],
            ),
            (
                "X-Api-Key: Token 0123456789abcdef0123",
                "X-Api-Key: [redacted]",
                &["Token", "0123456789abcdef0123"],
            ),
            (
                "X-Auth-Token: Bearer abc123",
                "X-Auth-Token: [redacted]",
                &["Bearer", "abc123"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r3 exact rendering for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_r3 contract");
            assert!(
                once.contains(REDACTED),
                "qa_r3 expected a marker for {input:?}"
            );
            let twice = redact(&once);
            assert_eq!(twice, once, "qa_r3 strict idempotency for {input:?}");
            assert_eq!(
                redact(&redact(input)),
                once,
                "qa_r3 strict fixed point for {input:?}"
            );
        }

        // The `-u` user half (`admin`) is intentionally preserved while the
        // password is the marker.
        let curl_u = redact("curl --api-key=demo -u admin:hunter2 https://x");
        assert!(
            curl_u.contains("-u admin:[redacted]"),
            "the `-u` user must stay and the password go: {curl_u:?}"
        );
        // The P2-2 stop-byte tail keeps exactly one separating space.
        assert_eq!(
            redact("X-Api-Key: word ;x"),
            "X-Api-Key: [redacted] ;x",
            "the space before `;` is preserved"
        );
    }

    /// Discriminant for [`super::CredentialHeader`] so the R3 classifier
    /// parity test can compare the `&str` and `&[u8]` call shapes without
    /// deriving `PartialEq` on the production ADT: `1` = SchemeCarrying,
    /// `2` = BareValue, `0` = `None`.
    fn qa_r3_header_shape(name: impl AsRef<[u8]>) -> u8 {
        match super::classify_credential_header(name) {
            Some(super::CredentialHeader::SchemeCarrying) => 1,
            Some(super::CredentialHeader::BareValue) => 2,
            None => 0,
        }
    }

    /// P2-4 single-classifier contract: `classify_credential_header` is the
    /// one closed classification every header site matches on and must agree
    /// across `&str` literals (the frozen predicate tests) and `&[u8]`
    /// slices (the R3 byte-slice call sites in `headers()` and
    /// `bare_value_end()`). The exact byte slices the guard feeds it are
    /// pinned, and base64 second tokens (with padding) must classify as
    /// ordinary bytes (`None`).
    #[test]
    fn qa_r3_classify_credential_header_str_bytes_parity() {
        let scheme: &[&str] = &[
            "Authorization",
            "authorization",
            "AUTHORIZATION",
            "Proxy-Authorization",
            "proxy-authorization",
            "PROXY-AUTHORIZATION",
        ];
        let bare: &[&str] = &[
            "Cookie",
            "cookie",
            "COOKIE",
            "X-Api-Key",
            "x-api-key",
            "X-API-KEY",
            "Api-Key",
            "X-Key",
            "PRIVATE-TOKEN",
            "private-token",
            "X-Auth-Token",
            "X-Foo-Token",
            "X-Client-Secret",
            "x-client-secret",
            "X-Db-Password",
            "X-Qux-Password",
        ];
        let ordinary: &[&str] = &[
            "Content-Type",
            "content-length",
            "X-Custom-Header",
            "Authorizationish",
            "Not-Authorization",
            "Token",
            "Key",
            "Secret",
            "Password",
            "Bearer",
            "Basic",
            "",
        ];

        for name in scheme {
            assert_eq!(qa_r3_header_shape(*name), 1, "{name:?} &str");
            assert_eq!(qa_r3_header_shape(name.as_bytes()), 1, "{name:?} &[u8]");
        }
        for name in bare {
            assert_eq!(qa_r3_header_shape(*name), 2, "{name:?} &str");
            assert_eq!(qa_r3_header_shape(name.as_bytes()), 2, "{name:?} &[u8]");
        }
        for name in ordinary {
            assert_eq!(qa_r3_header_shape(*name), 0, "{name:?} &str");
            assert_eq!(qa_r3_header_shape(name.as_bytes()), 0, "{name:?} &[u8]");
        }

        // Exact byte slices the R3 `bare_value_end` marker guard passes to
        // the classifier (a colon-stripped header prefix).
        assert_eq!(qa_r3_header_shape(b"Authorization"), 1);
        assert_eq!(qa_r3_header_shape(b"proxy-authorization"), 1);
        assert_eq!(qa_r3_header_shape(b"X-Api-Key"), 2);
        assert_eq!(qa_r3_header_shape(b"PRIVATE-TOKEN"), 2);
        // Base64 credential tokens — padded or not — are not header names.
        assert_eq!(qa_r3_header_shape(b"dXNlcjpwYXNz"), 0);
        assert_eq!(qa_r3_header_shape(b"YWRtaW46cGFzcw=="), 0);
        assert_eq!(qa_r3_header_shape(b"YWRtaW46cGFzcw="), 0);
    }

    /// R3 adversarial contract — work-order case 4: the GLUED authorization
    /// shape where the colon is directly attached to the scheme word
    /// (`Authorization:Basic <cred>`, no colon-space) must still have the
    /// Basic credential masked. The mandated combined line
    /// `X-Api-Key: demo Authorization:Basic dXNlcjpwYXNz` must mask both
    /// credentials and must not leave `dXNlcjpwYXNz` (the base64 of
    /// `user:pass`) raw. The spaced counterpart is pinned exactly in
    /// [`qa_r3_contract_exact_renderings_and_fixed_point`]; this test
    /// covers the glued family the header scan's spaced-colon gate does not
    /// enter. Every rendering must also be a strict fixed point.
    #[test]
    fn qa_r3_glued_authorization_colon_credential_is_redacted() {
        // (input, raw credential substring that must be gone)
        let cases: &[(&str, &str)] = &[
            // The exact R3 work-order case 4.
            (
                "X-Api-Key: demo Authorization:Basic dXNlcjpwYXNz",
                "dXNlcjpwYXNz",
            ),
            // Standalone glued Authorization with no preceding header.
            ("Authorization:Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
            // Glued shape carrying trailing base64 padding, combined.
            (
                "X-Api-Key: demo Authorization:Basic YWRtaW46cGFzcw==",
                "YWRtaW46cGFzcw==",
            ),
            // Glued shape with padding, standalone.
            ("Authorization:Basic YWRtaW46cGFzcw==", "YWRtaW46cGFzcw=="),
        ];
        let mut failures = Vec::new();
        for (input, secret) in cases {
            let once = redact(input);
            if once.contains(secret) {
                failures.push(format!(
                    "glued auth credential {secret:?} survived raw for input {input:?}; rendered {once:?}"
                ));
            }
            if !once.contains(REDACTED) {
                failures.push(format!(
                    "glued auth case produced no {REDACTED:?} marker for input {input:?}; rendered {once:?}"
                ));
            }
            let twice = redact(&once);
            if twice != once {
                failures.push(format!(
                    "glued auth rendering not idempotent for input {input:?}: {once:?} -> {twice:?}"
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "qa_r3 glued-authorization contract violated ({} case(s)):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// R4 acceptance group A: the glued-colon family from the R3 finding is
    /// fixed with exact renderings, and the URL userinfo / port /
    /// double-colon guards keep the authority shapes the `userinfo` pass
    /// owns untouched. Every arrow is an exact whole-pipeline pin plus the
    /// strict fixed point `redact(redact(s)) == redact(s)`.
    #[test]
    fn qa_r4_glued_colon_arrows_and_url_guards() {
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "Authorization:Basic dXNlcjpwYXNz",
                "Authorization:Basic [redacted]",
                &["dXNlcjpwYXNz"],
            ),
            (
                "Authorization:Basic YWRtaW46cGFzcw==",
                "Authorization:Basic [redacted]",
                &["YWRtaW46cGFzcw=="],
            ),
            (
                "X-Api-Key: demo Authorization:Basic dXNlcjpwYXNz",
                "X-Api-Key: [redacted] Authorization:Basic [redacted]",
                &["dXNlcjpwYXNz"],
            ),
            (
                "X-Api-Key: demo X-Db-Password:sample",
                "X-Api-Key: [redacted] X-Db-Password:[redacted]",
                &["sample"],
            ),
            // URL userinfo is owned by `userinfo`; the glued header arm must
            // not fire on the `scheme://name:` suffix.
            (
                "https://x-access-token:abc@github.com/o/r.git",
                "https://x-access-token:[redacted]@github.com/o/r.git",
                &[],
            ),
            // A double colon after a classified name is not a glued header.
            ("x-key::foo", "x-key::foo", &[]),
            // `my-api-key:8080` after `@` is an authority host:port, not a
            // glued credential header; only the URL password `p` goes.
            (
                "https://u:p@my-api-key:8080/x",
                "https://u:[redacted]@my-api-key:8080/x",
                &[],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r4 glued arrow for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_r4 glued");
            assert_eq!(redact(&once), once, "qa_r4 glued idempotency for {input:?}");
        }
        // The port guard must preserve the authority literally.
        let port = redact("https://u:p@my-api-key:8080/x");
        assert!(
            port.contains("@my-api-key:8080/x"),
            "port authority preserved: {port:?}"
        );
    }

    /// R4 acceptance group B (passing arrows): the broad second-token
    /// classifier no longer swallows a `-key` value token (`demo-key`), the
    /// short `Bearer abc123` third token collapses with the scheme word, the
    /// long bearer token is already a marker with `Bearer` preserved, and a
    /// spaced `Name :` marker is redacted by its own arm.
    #[test]
    fn qa_r4_next_marker_bearer_guard_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "X-Api-Key: Token demo-key",
                "X-Api-Key: [redacted]",
                &["demo-key", "Token"],
            ),
            (
                "X-Api-Key: demo Bearer abc123",
                "X-Api-Key: [redacted]",
                &["abc123", "Bearer", "demo"],
            ),
            (
                "X-Api-Key: demo Bearer abc12345",
                "X-Api-Key: [redacted] Bearer [redacted]",
                &["abc12345", "demo"],
            ),
            (
                "X-Api-Key: demo X-Api-Key : val",
                "X-Api-Key: [redacted] X-Api-Key : [redacted]",
                &["val"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r4 marker/bearer arrow for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_r4 marker/bearer");
            assert_eq!(
                redact(&once),
                once,
                "qa_r4 marker/bearer idempotency for {input:?}"
            );
        }
    }

    /// R4 acceptance group B security edge: when the Bearer-shaped second
    /// token is followed by a CLI flag (`--password <value>`), the flag's
    /// own password value must still be masked in the whole-pipeline output.
    /// The header guard is meant to leave the flag intact for the `flags`
    /// pass; this pins that end-to-end contract (and the minimal isolation
    /// shapes).
    #[test]
    fn qa_r4_bearer_then_password_flag_keeps_password_redacted() {
        // (input, canonical password token that must never survive)
        let cases: &[(&str, &str)] = &[
            // The exact R4 work-order case.
            ("X-Api-Key: demo Bearer --password hunter2", "hunter2"),
            // Minimal isolation: the bearer pass runs before headers/flags and
            // must not consume the flag name as a bearer token and orphan the
            // password value.
            ("Bearer --password hunter2", "hunter2"),
            // Control: the flags pass alone masks the value.
            ("--password hunter2", "hunter2"),
        ];
        let mut failures = Vec::new();
        for (input, secret) in cases {
            let once = redact(input);
            if once.contains(secret) {
                failures.push(format!(
                    "password token {secret:?} survived raw for input {input:?}; rendered {once:?}"
                ));
            }
            if redact(&once) != once {
                failures.push(format!("rendering not idempotent for {input:?}: {once:?}"));
            }
        }
        assert!(
            failures.is_empty(),
            "qa_r4 bearer/flag contract violated ({} case(s)):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// R4 acceptance group C: an adjacent `lhs=rhs` assignment (quoted or
    /// unquoted) stops the BareValue collapse and is masked by the
    /// assignments pass when it is a credential key; ordinary `stage=prod`
    /// is preserved; padded Base64 (`==` / `=`) is not mistaken for an
    /// assignment and still collapses with its scheme word; curl/JSON
    /// quoting is handled.
    #[test]
    fn qa_r4_adjacent_assignment_vs_base64_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            (
                r#"X-Api-Key: demo  API_KEY="sample""#,
                r#"X-Api-Key: [redacted]  API_KEY="[redacted]""#,
                &["sample"],
            ),
            // Ordinary non-credential assignment: the R4 guard stops the
            // header collapse before it and the assignments pass leaves the
            // stage value alone (no over-redaction).
            (
                "X-Api-Key: demo stage=prod",
                "X-Api-Key: [redacted] stage=prod",
                &[],
            ),
            (
                "X-Api-Key: demo API_KEY=sample",
                "X-Api-Key: [redacted] API_KEY=[redacted]",
                &["sample"],
            ),
            (
                "PRIVATE-TOKEN: Basic YWRtaW46cGFzcw==",
                "PRIVATE-TOKEN: [redacted]",
                &["YWRtaW46cGFzcw=="],
            ),
            (
                r#"curl -H "PRIVATE-TOKEN: Basic YWRtaW46cGFz=" https://x"#,
                r#"curl -H "PRIVATE-TOKEN: [redacted]" https://x"#,
                &["YWRtaW46cGFz="],
            ),
            (
                r#"{"X-Api-Key": "Basic YWRtaW46cGFz=", "user": "u"}"#,
                r#"{"X-Api-Key": "[redacted]", "user": "u"}"#,
                &["YWRtaW46cGFz="],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(
                &once, *expected,
                "qa_r4 assignment/base64 arrow for {input:?}"
            );
            qa_443_assert_absent(&once, secrets, "qa_r4 assignment/base64");
            assert_eq!(
                redact(&once),
                once,
                "qa_r4 assignment/base64 idempotency for {input:?}"
            );
        }
        // The ordinary stage assignment stays byte-for-byte.
        assert_eq!(
            redact("X-Api-Key: demo stage=prod"),
            "X-Api-Key: [redacted] stage=prod"
        );
    }

    /// R4 acceptance group D: a SchemeCarrying scheme word is followed by
    /// one or more horizontal spaces/tabs; all gaps are skipped and the
    /// credential token after them is masked while the scheme and the exact
    /// gap bytes survive.
    #[test]
    fn qa_r4_scheme_carrying_multi_space_and_tab() {
        let cases: &[(&str, &str)] = &[
            (
                "Authorization: token  sample",
                "Authorization: token  [redacted]",
            ),
            (
                "Proxy-Authorization: token\tsample",
                "Proxy-Authorization: token\t[redacted]",
            ),
        ];
        for (input, expected) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r4 scheme gap arrow for {input:?}");
            assert!(
                !once.contains("sample"),
                "qa_r4 scheme gap leaked sample: {once:?}"
            );
            assert_eq!(
                redact(&once),
                once,
                "qa_r4 scheme gap idempotency for {input:?}"
            );
        }
    }

    /// R4 acceptance group E: trailing unmatched `)` / `]` wrappers are
    /// peeled count-aware so the wrapper stays outside the collapsed marker;
    /// nested wrappers peel together; balanced inner parens (`foo(bar)`)
    /// are part of the value span; an already-redacted wrapped span is a
    /// fixed point.
    #[test]
    fn qa_r4_balanced_wrapper_peel_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "(X-Api-Key: Token demo123)",
                "(X-Api-Key: [redacted])",
                &["demo123"],
            ),
            (
                "[X-Api-Key: Token demo123]",
                "[X-Api-Key: [redacted]]",
                &["demo123"],
            ),
            (
                "([X-Api-Key: Token demo123])",
                "([X-Api-Key: [redacted]])",
                &["demo123"],
            ),
            (
                "X-Api-Key: foo(bar)",
                "X-Api-Key: [redacted]",
                &["foo", "bar"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r4 wrapper peel arrow for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_r4 wrapper peel");
            assert_eq!(
                redact(&once),
                once,
                "qa_r4 wrapper peel idempotency for {input:?}"
            );
        }
        // Already-redacted wrapped spans must survive another pass whole.
        for already in ["[X-Api-Key: [redacted]]", "(X-Api-Key: [redacted])"] {
            assert_eq!(
                redact(already),
                already,
                "qa_r4 redacted wrapper fixed point: {already:?}"
            );
        }
    }

    /// R5 acceptance (Round-5 Independent QA @ pinned head 700eca1c): the
    /// five Codex-CR fix groups — the bearer `--long-flag` guard while a
    /// single-dash base64url token is still redacted; the SchemeCarrying
    /// boundary predicate for flag gaps / a next header / an adjacent
    /// assignment; linear count-aware bracket peeling; the glued
    /// single-slash value with `::` / `//` non-regressions; and URL port
    /// terminators `?` / `#`. Every row pins the coordinator's exact
    /// rendering plus strict fixed-point idempotency. The R4 B4
    /// pass-order leak (`Bearer --password <value>` swallowing the flag so
    /// the flag value survived raw at 1842efb9) is the first rows.
    #[test]
    fn qa_r5_bearer_long_flag_and_dash_token_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "X-Api-Key: demo Bearer --password sample",
                "X-Api-Key: [redacted] --password [redacted]",
                &["sample", "Bearer"],
            ),
            (
                "Bearer -abcdefgh1234",
                "Bearer [redacted]",
                &["-abcdefgh1234"],
            ),
            // R4 B4 minimal reproducer with the original value: the long
            // flag is left for the flags pass and its value is masked.
            (
                "Bearer --password hunter2",
                "Bearer --password [redacted]",
                &["hunter2"],
            ),
            ("--password hunter2", "--password [redacted]", &["hunter2"]),
            // Equals-form long flag keeps the `=` and masks the value.
            (
                "Bearer --password=sample",
                "Bearer --password=[redacted]",
                &["sample"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r5 bearer/flag arrow for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_r5 bearer/flag");
            assert_eq!(
                redact(&once),
                once,
                "qa_r5 bearer/flag idempotency for {input:?}"
            );
        }
    }

    /// R5 groups 2/3: a SchemeCarrying scheme word followed by a tab or
    /// two spaces and a `--long-flag` boundary masks only the alphabetic
    /// word before the gap; the exact gap bytes and the flag rendering
    /// survive.
    #[test]
    fn qa_r5_scheme_carrying_flag_gap_arrows() {
        let cases: &[(&str, &str)] = &[
            (
                "Authorization: demo\t--password sample",
                "Authorization: [redacted]\t--password [redacted]",
            ),
            (
                "Authorization: demo  --password sample",
                "Authorization: [redacted]  --password [redacted]",
            ),
        ];
        for (input, expected) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r5 flag-gap arrow for {input:?}");
            assert!(
                !once.contains("sample"),
                "qa_r5 flag-gap leaked sample: {once:?}"
            );
            assert_eq!(
                redact(&once),
                once,
                "qa_r5 flag-gap idempotency for {input:?}"
            );
        }
    }

    /// R5 groups 4/5: a SchemeCarrying value whose post-gap token is
    /// another credential header (`Authorization: Basic …`) or a quoted
    /// adjacent assignment (`API_KEY="sample"`) stops the scheme span at
    /// the first alphabetic word; the marker / assignment passes own their
    /// secrets.
    #[test]
    fn qa_r5_scheme_carrying_next_header_and_assignment_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "Authorization: demo Authorization: Basic dXNlcjpwYXNz",
                "Authorization: [redacted] Authorization: Basic [redacted]",
                &["dXNlcjpwYXNz"],
            ),
            (
                r#"Authorization: demo API_KEY="sample""#,
                r#"Authorization: [redacted] API_KEY="[redacted]""#,
                &["sample"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(
                &once, *expected,
                "qa_r5 next-header/assignment arrow for {input:?}"
            );
            qa_443_assert_absent(&once, secrets, "qa_r5 next-header/assignment");
            assert_eq!(
                redact(&once),
                once,
                "qa_r5 next-header/assignment idempotency for {input:?}"
            );
        }
    }

    /// R5 group 5b: the ordinary SchemeCarrying multi-space/tab credential
    /// gaps keep the scheme and the exact gap; an already-redacted scheme
    /// credential is a strict fixed point (the boundary predicate excludes
    /// the REDACTED marker).
    #[test]
    fn qa_r5_scheme_gap_and_redacted_fixed_point() {
        let cases: &[(&str, &str)] = &[
            (
                "Authorization: token  sample",
                "Authorization: token  [redacted]",
            ),
            (
                "Proxy-Authorization: token\tsample",
                "Proxy-Authorization: token\t[redacted]",
            ),
            (
                "Authorization: Basic [redacted]",
                "Authorization: Basic [redacted]",
            ),
        ];
        for (input, expected) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r5 scheme-gap arrow for {input:?}");
            assert_eq!(
                redact(&once),
                once,
                "qa_r5 scheme-gap fixed point for {input:?}"
            );
        }
    }

    /// R5 group 6: a value followed by 50,000 unmatched trailing `]`
    /// brackets redacts only the value and preserves every bracket, with
    /// the exact rendering and a fixed point. The count-aware one-pass
    /// `header_value_end` keeps this linear (the pre-R5 rescan was O(N^2)).
    #[test]
    fn qa_r5_trailing_bracket_run_exact_and_idempotent() {
        let input = format!("X-Api-Key: sample{}", "]".repeat(50_000));
        let expected = format!("X-Api-Key: [redacted]{}", "]".repeat(50_000));
        let once = redact(&input);
        assert_eq!(once, expected, "qa_r5 50k-bracket exact rendering");
        assert!(
            !once.contains("sample"),
            "qa_r5 bracket run leaked the value"
        );
        assert_eq!(redact(&once), once, "qa_r5 50k-bracket idempotency");
    }

    /// R5 groups 7/8: a glued colon with a single leading slash is a
    /// credential value (`X-Api-Key:/demo`); `::` and `//` stay with the
    /// URL/header guards untouched; URL userinfo redacts only the password
    /// when the authority port is terminated by `?` or `#`.
    #[test]
    fn qa_r5_glued_slash_and_url_port_terminator_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            ("X-Api-Key:/demo", "X-Api-Key:[redacted]", &["demo"]),
            ("x-key::item", "x-key::item", &[]),
            ("x-key://host/path", "x-key://host/path", &[]),
            (
                "https://u:demo@x-token:8443?mode=1",
                "https://u:[redacted]@x-token:8443?mode=1",
                &["demo"],
            ),
            (
                "https://u:demo@x-token:8443#frag",
                "https://u:[redacted]@x-token:8443#frag",
                &["demo"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r5 glued/URL arrow for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_r5 glued/URL");
            assert_eq!(
                redact(&once),
                once,
                "qa_r5 glued/URL idempotency for {input:?}"
            );
        }
    }

    // ===================================================================
    // Independent QA Round-6 acceptance for PR #443, pinned production
    // head 0d5f39da ("R6 single-truth boundary alignment"). Additive
    // `#[cfg(test)]` tests only; the R3/R4/R5 suites above stay pinned and
    // every R6 arrow below carries an exact whole-pipeline rendering,
    // boundary-aware secret absence and a strict double-redaction fixed
    // point. The R6 production diff is redact.rs-only (+174/-50); these
    // tests consolidate the R5 adversarial tab carry-forward and the five
    // R6 alignment refinements from the Round-6 work order.
    // ===================================================================

    /// R7 re-pin of the R6 tab carry-forward after the mandated P2#4
    /// contract reversal (author commit aac3f232, Codex R6 item): the
    /// `flags()` value gap accepts only space/`=`, matching `main`. A TAB
    /// is a TSV/`sort` field separator (`sort -u\tlogs:today`), so a
    /// tab-separated credential flag is NOT a supported flag-value shape
    /// and its fields survive byte-for-byte. In the old seven-case matrix
    /// the combined `X-Api-Key: demo Bearer …` line still changes: the
    /// headers BareValue collapse masks `demo Bearer` (the all-letter
    /// first value plus the `Bearer` second token collapse into one span),
    /// while the tab-separated `--password\thunter2` tail survives. Every
    /// pin is an exact whole-pipeline rendering plus a strict fixed point.
    #[test]
    fn qa_r7_tab_is_tsv_sort_separator_not_flag_gap() {
        // (input, exact R7 rendering). Tab-separated flag shapes are
        // intentionally NOT consumed by `flags()` under the reverted main
        // contract; the raw tab fields are the pinned behavior.
        let cases: &[(&str, &str)] = &[
            ("--password\thunter2", "--password\thunter2"),
            ("--password \thunter2", "--password \thunter2"),
            ("--password\t hunter2", "--password\t hunter2"),
            ("Bearer\t--password\thunter2", "Bearer\t--password\thunter2"),
            (
                "X-Api-Key: demo Bearer --password\thunter2",
                "X-Api-Key: [redacted] --password\thunter2",
            ),
            ("--passwd\tpw2secret", "--passwd\tpw2secret"),
            ("-u\tadmin:hunter2", "-u\tadmin:hunter2"),
            ("sort -u\tlogs:today", "sort -u\tlogs:today"),
        ];
        for (input, expected) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r7 tab/TSV arrow for {input:?}");
            assert_eq!(
                redact(&once),
                once,
                "qa_r7 tab/TSV idempotency for {input:?}: {once:?}"
            );
        }
        // Contract guards: the TSV sort line keeps its tab and its
        // `logs:today` field; the unsupported tab flag keeps its secret
        // field verbatim (the accepted R7 contract reversal). The revert is
        // tab-specific: the space/`=` flag arms still redact exactly.
        let sort_line = redact("sort -u\tlogs:today");
        assert!(
            sort_line.contains('\t'),
            "TSV tab must survive: {sort_line:?}"
        );
        assert!(sort_line.contains("logs:today"));
        assert_eq!(redact("--password\thunter2"), "--password\thunter2");
        assert_eq!(redact("--password hunter2"), "--password [redacted]");
        assert_eq!(redact("-u admin:hunter2"), "-u admin:[redacted]");
    }

    /// R6 Fix 1: the bearer and SchemeCarrying boundary sites now share the
    /// single `is_credential_flag` predicate instead of the R5 blunt
    /// `starts_with("--")` / first-byte `-` guards. A `--…`-shaped token
    /// that is NOT an exact credential flag and NOT a credential-name
    /// `--name=…` assignment is the bearer/scheme credential itself and
    /// must be masked; only the owned flag shapes are left for the
    /// flags/assignments passes.
    #[test]
    fn qa_r6_shared_credential_flag_predicate_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            // A long `--`-prefixed bearer secret is still a bearer token;
            // the R5 blunt long-flag guard leaked this exact shape at
            // 700eca1c (no later pass owns a bare `--abcdefgh1234`).
            (
                "Bearer --abcdefgh1234",
                "Bearer [redacted]",
                &["--abcdefgh1234"],
            ),
            (
                "Bearer -abcdefgh1234",
                "Bearer [redacted]",
                &["-abcdefgh1234"],
            ),
            // Short dash tokens inside an Authorization scheme value are
            // masked by the SchemeCarrying header span regardless of the
            // bearer pass's token-length threshold.
            (
                "Authorization: Bearer -abc",
                "Authorization: Bearer [redacted]",
                &["-abc"],
            ),
            (
                "Authorization: Bearer --abc",
                "Authorization: Bearer [redacted]",
                &["--abc"],
            ),
            // A credential-name equals flag is a boundary for the scheme
            // word `demo`; the `--api-key=secret` token is then masked by
            // the header `=` value path (the name classifies via `-key`).
            (
                "Authorization: demo --api-key=secret",
                "Authorization: [redacted] --api-key=[redacted]",
                &["secret", "demo"],
            ),
            // Quoted credential flag: the quote bytes are preserved and the
            // value masked; the quote truncates the header token to
            // `--password=`, which still matches via secret_name("password").
            (
                r#"Authorization: demo --password="sample""#,
                r#"Authorization: [redacted] --password="[redacted]""#,
                &["sample", "demo"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r6 flag-predicate arrow for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_r6 flag-predicate");
            assert_eq!(
                redact(&once),
                once,
                "qa_r6 flag-predicate idempotency for {input:?}: {once:?}"
            );
        }
    }

    /// R6 Fix 2: a SchemeCarrying scheme word stops before an adjacent
    /// assignment only when the assignment LHS is itself a credential name
    /// (`credential_name_assignment` over the new `adjacent_assignment_lhs`).
    /// An arbitrary `lhs=rhs` is part of the scheme credential and collapses
    /// with the token (`Custom proof=sample` -> `Custom [redacted]`). The
    /// BareValue path keeps its broad ANY-LHS stop, so
    /// `X-Api-Key: demo stage=prod` collapses only `demo` and leaves the
    /// non-secret assignment for `assignments()` (which does not classify
    /// `stage`).
    #[test]
    fn qa_r6_scheme_carrying_credential_lhs_boundary_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "Authorization: Custom proof=sample",
                "Authorization: Custom [redacted]",
                &["sample"],
            ),
            (
                r#"Authorization: demo API_KEY="sample""#,
                r#"Authorization: [redacted] API_KEY="[redacted]""#,
                &["sample"],
            ),
            (
                "Authorization: demo API_KEY=sample",
                "Authorization: [redacted] API_KEY=[redacted]",
                &["sample"],
            ),
            (
                "X-Api-Key: demo stage=prod",
                "X-Api-Key: [redacted] stage=prod",
                &["demo"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r6 lhs-boundary arrow for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_r6 lhs-boundary");
            assert_eq!(
                redact(&once),
                once,
                "qa_r6 lhs-boundary idempotency for {input:?}: {once:?}"
            );
        }
        // The non-credential BareValue assignment is intentionally preserved
        // verbatim: the broad stop leaves `stage=prod` to assignments(),
        // whose secret-name predicate does not match `stage`.
        let preserved = redact("X-Api-Key: demo stage=prod");
        assert!(
            preserved.contains("stage=prod"),
            "qa_r6 non-secret assignment must survive: {preserved:?}"
        );
    }

    /// R6 Fixes 3/4: `accepts_glued_colon_after` is the ONE after-colon
    /// predicate shared by `glued_credential_colon_ok` and
    /// `next_header_marker` (a single leading `/` accepted at both sites;
    /// `::` and `//` rejected). The `@host:port` exemption now requires a
    /// real `scheme://…@` authority proven by `in_url_authority` (backward
    /// token scan, `://` in span, no `?`/`#` between separator and `@`).
    /// Scheme-less `@Name:value` shapes are therefore glued credential
    /// headers and are masked whole (query/fragment included in the glued
    /// span), while scheme-backed URL authorities keep the header gate
    /// closed and `userinfo` masks only the password, preserving port,
    /// query, fragment and path.
    #[test]
    fn qa_r6_glued_predicate_and_schemeless_at_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            // A second glued credential marker inside a SchemeCarrying value
            // is recognized through the shared predicate; the Authorization
            // scheme word `demo` and the nested `X-Api-Key:/sample` value
            // are each masked by their owning header spans.
            (
                "Authorization: demo X-Api-Key:/sample",
                "Authorization: [redacted] X-Api-Key:[redacted]",
                &["demo", "sample"],
            ),
            // Scheme-less @-prefixed glued headers are no longer exempt: the
            // backward authority scan finds no `scheme://` span.
            ("@X-Token:8080", "@X-Token:[redacted]", &["8080"]),
            (
                "see @X-Token:8080 here",
                "see @X-Token:[redacted] here",
                &["8080"],
            ),
            (
                "@X-Db-Password:123456?mode=1",
                "@X-Db-Password:[redacted]",
                &["123456"],
            ),
            (
                "@X-Db-Password:123456#frag",
                "@X-Db-Password:[redacted]",
                &["123456"],
            ),
            // Scheme-backed authorities stay exempt from the glued-header
            // gate; userinfo masks only the password and preserves the
            // port/query/fragment/path.
            (
                "https://u:demo@x-token:8443?mode=1",
                "https://u:[redacted]@x-token:8443?mode=1",
                &["demo"],
            ),
            (
                "https://u:demo@x-token:8443#frag",
                "https://u:[redacted]@x-token:8443#frag",
                &["demo"],
            ),
            (
                "https://u:p@my-api-key:8080/x",
                "https://u:[redacted]@my-api-key:8080/x",
                &["p"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(
                &once, *expected,
                "qa_r6 glued/authority arrow for {input:?}"
            );
            qa_443_assert_absent(&once, secrets, "qa_r6 glued/authority");
            assert_eq!(
                redact(&once),
                once,
                "qa_r6 glued/authority idempotency for {input:?}: {once:?}"
            );
        }
    }

    // ===================================================================
    // Independent QA Round-7 acceptance for PR #443, pinned production
    // head aac3f232 ("R7 close Codex R6 flag-suffix, quoted-param and
    // authority items"). Test-only additions: the two R6 tab pins are
    // re-pinned to the reverted TSV contract as
    // qa_r7_tab_is_tsv_sort_separator_not_flag_gap and the attention
    // projection test qa_r7_question_tab_tsv_contract_projection; the
    // compact R7 fix arrows and the linearity sanity bound follow. The
    // R3/R4/R5/R6 suites above stay pinned and green.
    // ===================================================================

    /// R7 Codex R6 fix arrows (author commit aac3f232): the flag-name
    /// suffix predicate must not mistake `bypass-mode` (whose whole name
    /// contains `PASS`) for a credential flag; quoted SchemeCarrying auth
    /// parameters must be collapsed through their closing quote; and an
    /// `@name:secret` sitting in a URL PATH must be treated as a glued
    /// credential header rather than a real authority. Every case pins the
    /// exact whole-pipeline rendering, boundary-aware secret absence and
    /// strict idempotency.
    #[test]
    fn qa_r7_codex_r6_final_contract_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            // P1#1: `--user=admin:sample` keeps the `admin:` user half and
            // masks only the password after the colon via the `--user` arm's
            // user:password split with the `=` value gap.
            (
                "Bearer --user=admin:sample",
                "Bearer --user=admin:[redacted]",
                &["sample"],
            ),
            // Shared predicate: a long `--`-shaped bearer secret that is
            // not a credential flag is masked whole by the bearer pass.
            (
                "Bearer --abcdefgh1234",
                "Bearer [redacted]",
                &["--abcdefgh1234"],
            ),
            // P1#1 root cause: `--bypass-mode=sample` classifies through the
            // trailing ident suffix `mode` (not the PASS-containing whole
            // name), so it is not a credential flag and bearer collapses
            // the entire token.
            (
                "Bearer --bypass-mode=sample",
                "Bearer [redacted]",
                &["sample", "bypass-mode"],
            ),
            // P1#2: a quoted auth parameter inside a SchemeCarrying span is
            // collapsed through the matching closing quote.
            (
                "Authorization: Custom proof=\"sample\"",
                "Authorization: Custom [redacted]",
                &["sample"],
            ),
            // P2#1: an arbitrary hyphenated LHS whose trailing suffix is not
            // a secret name is part of the scheme credential and collapses.
            (
                "Authorization: Custom bypass-mode=sample",
                "Authorization: Custom [redacted]",
                &["sample", "bypass-mode"],
            ),
            // P2#2/#3: the `@x-api-key:secret` sits after a path segment, so
            // the forward authority tracker records no real authority and
            // the glued header marker is masked; the URL prefix stays intact.
            (
                "http://example.test:8080/path/@x-api-key:secret",
                "http://example.test:8080/path/@x-api-key:[redacted]",
                &["secret"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r7 contract arrow for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_r7 contract");
            assert_eq!(
                redact(&once),
                once,
                "qa_r7 contract idempotency for {input:?}: {once:?}"
            );
        }
    }

    /// P2#2/#3 linearity sanity: the old per-glued-colon backward authority
    /// scan was quadratic on repeated `@x-key:1,` markers. The R7 single
    /// forward pass must stay linear and mask every marker. The bound is
    /// deliberately generous for a contended debug test build; a quadratic
    /// regression at N=20_000 would blow past it.
    #[test]
    fn qa_r7_repeated_glued_at_is_linear_time() {
        let n = 20_000usize;
        let input = "@x-key:1,".repeat(n);
        let started = std::time::Instant::now();
        let once = redact(&input);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "qa_r7 linearity bound exceeded: {elapsed:?} for {n} repeated markers"
        );
        let marker = "@x-key:[redacted],";
        assert_eq!(
            once.matches(marker).count(),
            n,
            "every repeated glued marker must render as one redacted marker"
        );
        assert!(!once.contains('1'), "glued value `1` survived: {once:?}");
        assert_eq!(redact(&once), once, "qa_r7 linearity idempotency");
    }

    /// R8 Codex R7 P1 arrows (author commit 0f900300): escaped auth
    /// parameters whose runtime bytes contain literal backslash+quote
    /// (`name=\"value\"` inside JSON or a double-quoted shell argument),
    /// the RFC 7235 comma-separated `Digest` parameter list collapsing to
    /// one marker while a sibling JSON key is preserved, the unterminated
    /// escaped-param trace where the outer wrapper quote/brace survive, and
    /// the frozen `https://u:p@x-token:8443/path` authority fixed point
    /// protected by the strictly O(N) authority scan's bracket balance.
    /// Every row pins the exact whole-pipeline rendering, boundary-aware
    /// secret absence and strict idempotence (`redact(redact(x)) == redact(x)`).
    #[test]
    fn qa_r8_codex_r7_p1_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            // R8 P1#1 trace 5: JSON-embedded Authorization with literal
            // backslash-escaped quotes around the Custom proof parameter.
            (
                r#"{"Authorization":"Custom proof=\"sample\""}"#,
                r#"{"Authorization":"Custom [redacted]"}"#,
                &["sample", "proof"],
            ),
            // R8 P1#1 trace 6: the same escaped shape inside a double-quoted
            // shell `-H` argument; the outer shell wrapper quote survives.
            (
                r#"curl -H "Authorization: Custom proof=\"sample\"""#,
                r#"curl -H "Authorization: Custom [redacted]""#,
                &["sample", "proof"],
            ),
            // R8 P1#1 trace 7: RFC 7235 comma list with three params; the
            // whole Digest challenge collapses to scheme + one marker and
            // every parameter name/value disappears.
            (
                "Authorization: Digest username=\"Mufasa\", realm=\"test\", response=\"6629fae4\"",
                "Authorization: Digest [redacted]",
                &[
                    "Mufasa", "test", "6629fae4", "username", "realm", "response",
                ],
            ),
            // R8 P1#1 trace 8: the comma list with escaped quotes inside a
            // JSON string; the sibling `"user": "u"` key/value is preserved.
            (
                r#"{"Authorization": "Digest username=\"Mufasa\", realm=\"test\", response=\"6629fae4\"", "user": "u"}"#,
                r#"{"Authorization": "Digest [redacted]", "user": "u"}"#,
                &[
                    "Mufasa", "test", "6629fae4", "username", "realm", "response",
                ],
            ),
            // R8 P1#1 unterminated escaped parameter: the scan stops before
            // the outer JSON wrapper quote, so the wrapper quote and brace
            // survive while the param name/value collapse.
            (
                r#"{"Authorization":"Custom proof=\"unterminated"}"#,
                r#"{"Authorization":"Custom [redacted]"}"#,
                &["unterminated", "proof"],
            ),
            // R8 P1#2 frozen scheme-authority arrow: the userinfo password
            // is masked while the `x-token:8443` host:port stays intact.
            (
                "https://u:p@x-token:8443/path",
                "https://u:[redacted]@x-token:8443/path",
                &["p"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r8 R7-P1 arrow for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_r8 R7-P1");
            assert_eq!(
                redact(&once),
                once,
                "qa_r8 strict idempotency for {input:?}: {once:?}"
            );
        }
        // The literal fixed-point spelling from the R8 mandate must be a
        // no-op under a second full pipeline pass (bracket-balance path).
        let fixed = "https://u:[redacted]@x-token:8443/path";
        assert_eq!(redact(fixed), fixed, "qa_r8 authority fixed point");
    }

    /// R8/R9 P1#2 linearity sanity for the repeated URL shape that drove the
    /// quadratic old authority scan: `"https://u:p@h.test/,".repeat(5000)`
    /// is ~100 KB and the old unbounded `value_end` scan visited O(N^2)
    /// bytes from every `://`. The R8 bounded scan (R9 keeps the next-`://`
    /// disjoint-span break and allows commas inside an authority) must finish
    /// well inside the generous debug-contention bound. This is a TIMING
    /// sanity only: the pre-existing `userinfo()` pass's greedy scan over a
    /// comma-joined LIST of authorities is the separate Issue #459 follow-up
    /// explicitly split out of PR #443, so the exact per-repeat expansion is
    /// intentionally not pinned here. The output must still be a strict
    /// redaction fixed point and must not contain the raw `u:p` userinfo
    /// secret (assertions that stay valid both before and after the #459 fix).
    #[test]
    fn qa_r9_repeated_authority_url_is_linear_time() {
        let n = 5_000usize;
        let input = "https://u:p@h.test/,".repeat(n);
        let started = std::time::Instant::now();
        let once = redact(&input);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "qa_r9 URL linearity bound exceeded: {elapsed:?} for {n} repeated authorities"
        );
        assert!(
            once.starts_with("https://u:[redacted]@h.test/,"),
            "qa_r9 repeat probe must redact the leading authority: {once:?}"
        );
        assert!(!once.contains("u:p"), "raw userinfo password survived");
        assert_eq!(redact(&once), once, "qa_r9 URL repeat idempotency");
    }

    /// R9 Codex R8 micro-patch arrows (author commit 8ae6c14f): (1) a
    /// horizontal space before the comma in an RFC 7235 parameter list is
    /// peeked so `username="u" , response=…` still collapses whole;
    /// (2) empty quoted auth params (`realm=""`, including JSON-escaped
    /// `realm=\"\"`) are real parameters and do not break the list;
    /// (3) the escaped-quote scan counts the consecutive-backslash run with
    /// k%4 parity — k=3 (`\\\"` embedded escaped quote) is skipped in-value
    /// and k=5 (terminal `\\\\\"`) consumes the parameter close; (4) a comma
    /// inside the URL userinfo password is legal in the authority scan so the
    /// `x-token:8443` host:port exemption still fires. Every row pins the
    /// exact whole-pipeline rendering, boundary-aware secret absence and
    /// strict idempotence.
    #[test]
    fn qa_r9_codex_r8_items_arrows() {
        let cases: &[(&str, &str, &[&str])] = &[
            // R9 #1a: horizontal whitespace before the comma between params.
            (
                "Authorization: Digest username=\"u\" , response=\"6629fae4\"",
                "Authorization: Digest [redacted]",
                &["6629fae4", "username", "response"],
            ),
            // R9 #1b: an empty quoted realm parameter in a plain header list.
            (
                "Authorization: Digest username=\"u\", realm=\"\", response=\"6629fae4\"",
                "Authorization: Digest [redacted]",
                &["6629fae4", "username", "realm", "response"],
            ),
            // R9 #1b + escaped list: an empty escaped realm inside a JSON
            // string; the sibling `"user": "u"` key/value must survive.
            (
                r#"{"Authorization":"Custom realm=\"\", response=\"6629fae4\"","user":"u"}"#,
                r#"{"Authorization":"Custom [redacted]","user":"u"}"#,
                &["6629fae4", "realm", "response"],
            ),
            // R9 #2 k=3: three backslashes before an embedded quote
            // (`left\\\"suffixSecrets`): that quote is an in-value escaped
            // sequence, so scanning continues and the suffix collapses.
            (
                r#"{"Authorization":"Custom proof=\"left\\\"suffixSecrets\"","user":"u"}"#,
                r#"{"Authorization":"Custom [redacted]","user":"u"}"#,
                &["suffixSecrets", "left", "proof"],
            ),
            // R9 #2 k=5: five backslashes before the terminal parameter quote
            // (`a\\\\\"`): k ≡ 1 (mod 4) consumes the run + quote as close.
            (
                r#"{"Authorization":"Custom proof=\"a\\\\\"","user":"u"}"#,
                r#"{"Authorization":"Custom [redacted]","user":"u"}"#,
                &[],
            ),
            // R9 #4: a comma inside the userinfo password; host:port intact.
            (
                "https://u:p,word@x-token:8443/path",
                "https://u:[redacted]@x-token:8443/path",
                &["word"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let once = redact(input);
            assert_eq!(&once, *expected, "qa_r9 R8-item arrow for {input:?}");
            qa_443_assert_absent(&once, secrets, "qa_r9 R8-items");
            assert_eq!(
                redact(&once),
                once,
                "qa_r9 strict idempotency for {input:?}: {once:?}"
            );
        }
        // The mandated marker URL is itself the strict fixed point.
        let fixed = "https://u:[redacted]@x-token:8443/path";
        assert_eq!(redact(fixed), fixed, "qa_r9 comma-password fixed point");
    }
}
