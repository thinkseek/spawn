//! Credentials out of the free text the log keeps.

use std::borrow::Cow;
use std::ops::Range;

use serde_json::Value;

use crate::event::EventKind;

/// What a credential is replaced with.
pub const REDACTED: &str = "[redacted]";

/// One span a redaction pass replaced and the rule that matched it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactionHit {
    /// Stable slug of the pass that made the replacement: `private-key-block`,
    /// `stray-key-row`, `prefixed-key`, `bearer-token`, `credential-header`,
    /// `url-userinfo`, `json-secret-key`, `credential-flag` or
    /// `secret-assignment`.
    pub rule: &'static str,
    /// The exact text that was replaced in that pass's input.
    pub matched: String,
}

/// How aggressively a text is treated as credential-shaped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    /// Free text / log sanitization: maximum recall. A lone row of 60+ mixed-case
    /// base64-ish characters goes even when it is a word-like identifier.
    Log,
    /// Structured records (handoffs, contracts): only high-precision shapes are
    /// refused. A lone long *pure-alphabetic* mixed-case row is a name (for
    /// example a Swift test method), not a key fragment; rows carrying digits or
    /// base64 punctuation still go.
    Record,
}

/// Collects the rules a pipeline fires, for actionable refusals.
#[derive(Default)]
struct Trace {
    hits: Vec<RedactionHit>,
}

impl Trace {
    fn push(&mut self, rule: &'static str, matched: &[u8]) {
        self.hits.push(RedactionHit {
            rule,
            matched: String::from_utf8_lossy(matched).into_owned(),
        });
    }
}

/// `text` with every credential of an obvious shape replaced by
pub fn redact(text: &str) -> String {
    run_cow(text, Policy::Log, None).into_owned()
}

/// Redact a structured record's string value with the precision policy used by
/// the handoff/contract credential gate. See [`Policy::Record`].
pub fn redact_record(text: &str) -> String {
    run_cow(text, Policy::Record, None).into_owned()
}

/// [`redact`] plus the rule and exact span each replacement matched.
pub fn redact_traced(text: &str) -> (String, Vec<RedactionHit>) {
    let mut trace = Trace::default();
    let out = run_cow(text, Policy::Log, Some(&mut trace)).into_owned();
    (out, trace.hits)
}

/// [`redact_record`] plus the rule and exact span each replacement matched.
pub fn redact_record_traced(text: &str) -> (String, Vec<RedactionHit>) {
    let mut trace = Trace::default();
    let out = run_cow(text, Policy::Record, Some(&mut trace)).into_owned();
    (out, trace.hits)
}

fn apply(input: Cow<'_, str>, step: impl FnOnce(&str) -> Cow<'_, str>) -> Cow<'_, str> {
    if let Cow::Owned(out) = step(&input) {
        return Cow::Owned(out);
    }
    input
}

fn run_cow<'a>(text: &'a str, policy: Policy, mut trace: Option<&mut Trace>) -> Cow<'a, str> {
    let mut text = Cow::Borrowed(text);
    text = apply(text, |s| private_keys(s, policy, trace.as_deref_mut()));
    text = apply(text, |s| prefixed_keys(s, trace.as_deref_mut()));
    text = apply(text, |s| bearer(s, trace.as_deref_mut()));
    text = apply(text, |s| headers(s, trace.as_deref_mut()));
    text = apply(text, |s| userinfo(s, trace.as_deref_mut()));
    text = apply(text, |s| json_keys(s, trace.as_deref_mut()));
    text = apply(text, |s| flags(s, trace.as_deref_mut()));
    apply(text, |s| assignments(s, trace))
}

fn redact_in_place(text: &mut String) -> bool {
    if let Cow::Owned(out) = run_cow(text, Policy::Log, None) {
        *text = out;
        return true;
    }
    false
}

/// Redact the free-text fields of `kind`: engine and command errors,
pub fn redact_event(kind: &mut EventKind) {
    let clean_opt = |opt: &mut Option<String>| {
        if let Some(text) = opt {
            redact_in_place(text);
        }
    };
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
        } => {
            redact_in_place(error);
        }
        EventKind::ScreenObserved { evidence, .. } => {
            redact_in_place(evidence);
        }
        EventKind::ToolStarted {
            summary: Some(summary),
            summary_whole,
            ..
        } => *summary_whole &= !redact_in_place(summary),
        EventKind::ObservationRecorded { observation } => {
            clean_opt(&mut observation.human_question);
            clean_opt(&mut observation.attention_reason);
            if let Some(evidence) = observation.evidence.as_mut() {
                redact_strings(evidence);
            }
        }
        EventKind::AgentObserved {
            summary, metadata, ..
        } => {
            clean_opt(summary);
            redact_strings(metadata);
        }
        EventKind::ModelUsage {
            message_id, model, ..
        } => {
            *message_id = safe_key(message_id);
            redact_in_place(model);
        }
        EventKind::AgentQueueUpdated { summary, error, .. } => {
            clean_opt(summary);
            clean_opt(error);
        }
        _ => {}
    }
}

pub(crate) fn redacted_key(text: &str) -> String {
    format!("{REDACTED}:sha256:{}", key_digest(text))
}

fn key_digest(text: &str) -> String {
    crate::node_proto::codec::sha256_hex(text.as_bytes())[..32].to_string()
}

pub(crate) fn safe_key(text: &str) -> String {
    if matches!(run_cow(text, Policy::Log, None), Cow::Owned(_)) {
        redacted_key(text)
    } else if text
        .strip_prefix(REDACTED)
        .is_some_and(|rest| rest.starts_with(':'))
        || text.starts_with("literal:")
    {
        format!("literal:sha256:{}", key_digest(text))
    } else {
        text.to_string()
    }
}

/// Apply credential redaction to every string key and value in a JSON payload.
pub fn redact_strings(value: &mut Value) {
    match value {
        Value::String(text) => {
            redact_in_place(text);
        }
        Value::Array(items) => items.iter_mut().for_each(redact_strings),
        Value::Object(fields) => {
            if fields
                .keys()
                .all(|key| matches!(run_cow(key, Policy::Log, None), Cow::Borrowed(_)))
            {
                fields.values_mut().for_each(redact_strings);
                return;
            }
            for (key, mut child) in std::mem::take(fields) {
                redact_strings(&mut child);
                let mut unique = match run_cow(&key, Policy::Log, None) {
                    Cow::Owned(out) => out,
                    Cow::Borrowed(_) => key,
                };
                if fields.contains_key(&unique) {
                    let base = unique;
                    let mut suffix = 1usize;
                    unique = format!("{base}#{suffix}");
                    while fields.contains_key(&unique) {
                        suffix += 1;
                        unique = format!("{base}#{suffix}");
                    }
                }
                fields.insert(unique, child);
            }
        }
        _ => {}
    }
}

fn word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn ends_with_ignore_ascii_case(bytes: &[u8], suffix: &[u8]) -> bool {
    bytes.len() >= suffix.len() && bytes[bytes.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

fn contains_ignore_ascii_case(bytes: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && bytes
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

fn word_boundary(bytes: &[u8], at: usize) -> bool {
    at == 0 || !word_byte(bytes[at - 1])
}

fn skip_while(bytes: &[u8], at: usize, pred: impl Fn(u8) -> bool) -> usize {
    at + bytes[at..].iter().take_while(|&&b| pred(b)).count()
}

fn skip_hspace(bytes: &[u8], at: usize) -> usize {
    skip_while(bytes, at, |b| b == b' ' || b == b'\t')
}

fn rewrite_bytes<'a>(
    text: &'a str,
    rule: &'static str,
    mut trace: Option<&mut Trace>,
    trigger: impl Fn(u8) -> bool,
    mut step: impl FnMut(&[u8], usize) -> Result<(usize, usize), usize>,
) -> Cow<'a, str> {
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut at = 0usize;
    while let Some(offset) = bytes[at..].iter().position(|&b| trigger(b)) {
        at += offset;
        match step(bytes, at) {
            Ok((keep_to, skip_to)) => {
                if let Some(trace) = trace.as_deref_mut() {
                    trace.push(rule, &bytes[keep_to..skip_to]);
                }
                let buf = out.get_or_insert_with(|| String::with_capacity(bytes.len()));
                buf.push_str(&text[copied..keep_to]);
                buf.push_str(REDACTED);
                copied = skip_to;
                at = skip_to;
            }
            Err(n) => at += n,
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

fn redact_span(bytes: &[u8], start: usize, end: usize) -> Option<(usize, usize)> {
    (end > start && &bytes[start..end] != REDACTED.as_bytes()).then_some((start, end))
}

fn starts_with_ignoring_case(bytes: &[u8], at: usize, word: &str) -> bool {
    bytes
        .get(at..at + word.len())
        .is_some_and(|slice| slice.eq_ignore_ascii_case(word.as_bytes()))
}

const KEY_ROW: usize = 8;
const KEY_LAST_ROW: usize = 2;
const KEY_RUN: usize = 2;
const STRAY_KEY_ROW: usize = 60;

fn private_keys<'a>(text: &'a str, policy: Policy, mut trace: Option<&mut Trace>) -> Cow<'a, str> {
    if text.len() < 25 {
        return Cow::Borrowed(text);
    }
    let mut out = String::new();
    let mut copied = 0;
    let mut cut = |start: usize, stop: usize| {
        out.push_str(&text[copied..start]);
        out.push_str(REDACTED);
        copied = stop;
    };
    let mut at = 0;
    let mut ends_left = true;
    while let Some((start, stop, begins)) = pem_marker(text, at, &["BEGIN ", "END "]) {
        let end = if begins && ends_left {
            pem_marker(text, stop, &["END "])
        } else {
            None
        };
        ends_left &= !begins || end.is_some();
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
            stray_rows(text, at, from, &mut cut, policy, trace.as_deref_mut());
            if let Some(trace) = trace.as_deref_mut() {
                trace.push("private-key-block", &text.as_bytes()[from..to]);
            }
            cut(from, to);
            at = to;
        }
    }
    stray_rows(text, at, text.len(), &mut cut, policy, trace);
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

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

fn rows_below(below: &str) -> (usize, Range<usize>) {
    let mut lines = below.split('\n');
    let line = lines.next().unwrap_or_default();
    let (inline, beyond) = beside_marker(line, false);
    if matches!(beyond, Beyond::End) {
        return (inline, 0..0);
    }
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

enum Beyond {
    Gutter,
    Text,
    End,
}

fn beside_marker(line: &str, before_end: bool) -> (usize, Beyond) {
    let line = if before_end { unnumbered(line) } else { line };
    let pieces: Vec<&str> = if before_end {
        line.rsplit([' ', '\t', '\r']).collect()
    } else {
        line.split([' ', '\t', '\r']).collect()
    };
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

fn stray_rows(
    text: &str,
    from: usize,
    to: usize,
    cut: &mut impl FnMut(usize, usize),
    policy: Policy,
    mut trace: Option<&mut Trace>,
) {
    let mut start = from;
    for row in text[from..to].split('\n') {
        let stray = row.len() >= STRAY_KEY_ROW
            && key_row(row).is_some_and(|token| {
                token.len() >= STRAY_KEY_ROW
                    && token.bytes().any(|byte| byte.is_ascii_uppercase())
                    && token.bytes().any(|byte| byte.is_ascii_lowercase())
                    // In structured records a long pure-alphabetic mixed-case
                    // row is a word-like identifier (a test method or symbol),
                    // not key material; require a digit or base64 punctuation
                    // to keep catching raw encoded keys.
                    && (policy == Policy::Log
                        || token.bytes().any(|byte| !byte.is_ascii_alphabetic()))
            });
        if stray {
            if let Some(trace) = trace.as_deref_mut() {
                trace.push("stray-key-row", row.as_bytes());
            }
            cut(start, start + row.len());
        }
        start += row.len() + 1;
    }
}

fn key_row(row: &str) -> Option<&str> {
    bare_base64(unnumbered(row.trim_end_matches(gutter)))
}

fn bare_base64(token: &str) -> Option<&str> {
    let data = token.trim_end_matches('=');
    let base64 = data.bytes().all(base64_digit);
    (base64 && !data.is_empty() && token.len() - data.len() <= 2).then_some(token)
}

fn base64_digit(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"+/".contains(&byte)
}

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

fn armor_header(line: &str) -> bool {
    let line = unnumbered(line.trim_end_matches(gutter));
    let Some((name, _)) = line.split_once(':') else {
        return false;
    };
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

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

fn gutter(c: char) -> bool {
    (c.is_whitespace() && !matches!(c, '\u{b}' | '\u{85}'))
        || "\u{2502}\u{2503}\u{2551}|\u{23bf}".contains(c)
}

fn prefixed_keys<'a>(text: &'a str, trace: Option<&mut Trace>) -> Cow<'a, str> {
    const PREFIXES: [(&str, usize); 7] = [
        ("github_pat_", 20),
        ("ghp_", 20),
        ("gho_", 20),
        ("ghu_", 20),
        ("ghs_", 20),
        ("ghr_", 20),
        ("sk-", 16),
    ];
    let trigger = |b| matches!(b, b'g' | b's' | b'A');
    rewrite_bytes(text, "prefixed-key", trace, trigger, |bytes, at| {
        if word_boundary(bytes, at) {
            let length = PREFIXES.iter().find_map(|(prefix, least)| {
                let rest = bytes[at..].strip_prefix(prefix.as_bytes())?;
                let body = skip_while(rest, 0, word_byte);
                (body >= *least).then_some(prefix.len() + body)
            });
            let aws = bytes.get(at..at + 20).is_some_and(|key| {
                key.starts_with(b"AKIA")
                    && key[4..]
                        .iter()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    && bytes.get(at + 20).is_none_or(|&next| !word_byte(next))
            });
            if let Some(len) = elided_sk_key_len(&bytes[at..])
                .or(length)
                .or(aws.then_some(20))
            {
                return Ok((at, at + len));
            }
        }
        Err(1)
    })
}

/// Length of an elided `sk-...<tail>` key at the start of `bytes`, if any.
pub fn elided_sk_key_len(bytes: &[u8]) -> Option<usize> {
    let rest = bytes.strip_prefix(b"sk-")?;
    let head = skip_while(rest, 0, word_byte);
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
    let tail = skip_while(after, dots, |b| {
        b.is_ascii_graphic() && !b"'\"`,;)]}>".contains(&b)
    }) - dots;
    (tail >= 4).then_some(3 + head + dots + tail)
}

fn bearer<'a>(text: &'a str, trace: Option<&mut Trace>) -> Cow<'a, str> {
    let trigger = |b| matches!(b, b'b' | b'B');
    rewrite_bytes(text, "bearer-token", trace, trigger, |bytes, at| {
        if word_boundary(bytes, at) && starts_with_ignoring_case(bytes, at, "bearer") {
            let start = skip_hspace(bytes, at + 6);
            let end = skip_while(bytes, start, |b| {
                b.is_ascii_alphanumeric() || b"-._~+/=_".contains(&b)
            });
            if start > at + 6 && end - start >= 8 && !is_credential_flag(&bytes[start..end]) {
                return Ok((start, end));
            }
        }
        Err(1)
    })
}

fn value_end(bytes: &[u8], start: usize, stops: &[u8]) -> usize {
    skip_while(bytes, start, |b| {
        !b.is_ascii_whitespace() && !stops.contains(&b)
    })
}

fn obs_fold_end(bytes: &[u8], mut at: usize) -> Option<usize> {
    at += usize::from(bytes.get(at) == Some(&b'\r'));
    if bytes.get(at) != Some(&b'\n') {
        return None;
    }
    let indent = skip_while(bytes, at + 1, |b| b == b' ' || b == b'\t');
    (indent > at + 1).then_some(indent)
}

fn skip_hspace_fold(bytes: &[u8], mut at: usize) -> usize {
    loop {
        at = skip_hspace(bytes, at);
        match obs_fold_end(bytes, at) {
            Some(next) => at = next,
            None => return at,
        }
    }
}

fn scan_quoted_end(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut end = start;
    while end < bytes.len() && bytes[end] != quote && !matches!(bytes[end], b'\r' | b'\n') {
        end += if bytes[end] == b'\\'
            && end + 1 < bytes.len()
            && !matches!(bytes[end + 1], b'\r' | b'\n')
        {
            2
        } else {
            1
        };
    }
    end
}

fn header_value_end(bytes: &[u8], start: usize, opening_quote: Option<u8>) -> usize {
    let mut end = start;
    while end < bytes.len() {
        let byte = bytes[end];
        if matches!(byte, b'\r' | b'\n') {
            if let Some(next) = obs_fold_end(bytes, end) {
                end = next;
                continue;
            }
            break;
        }
        match opening_quote {
            Some(quote) => {
                if byte == b'\\'
                    && end + 1 < bytes.len()
                    && !matches!(bytes[end + 1], b'\r' | b'\n')
                {
                    end += 2;
                    continue;
                }
                if byte == quote {
                    break;
                }
            }
            None if byte.is_ascii_whitespace() || b"\"',;}".contains(&byte) => break,
            None => {}
        }
        end += 1;
    }
    let (mut open_p, mut close_p, mut open_b, mut close_b) = (0usize, 0usize, 0usize, 0usize);
    for &byte in &bytes[start..end] {
        match byte {
            b'(' => open_p += 1,
            b')' => close_p += 1,
            b'[' => open_b += 1,
            b']' => close_b += 1,
            _ => {}
        }
    }
    while end > start {
        match bytes[end - 1] {
            b')' if close_p > open_p => close_p -= 1,
            b']' if close_b > open_b => close_b -= 1,
            _ => break,
        }
        end -= 1;
    }
    end
}

fn accepts_glued_colon_after(rest: &[u8]) -> bool {
    let Some(&first) = rest.first() else {
        return false;
    };
    !first.is_ascii_whitespace()
        && first != b':'
        && !b"\"',;})]".contains(&first)
        && !rest.starts_with(b"//")
}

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
                    && !is_path_delimited_port(&url_part[colon + 1..last_at])
            });
    userinfo_is_real.then_some(at + 3 + last_at + 1)
}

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

fn adjacent_assignment(
    bytes: &[u8],
    second_end: usize,
    second_tok: &[u8],
    opening_quote: Option<u8>,
) -> bool {
    adjacent_assignment_lhs(second_tok, bytes, second_end, opening_quote).is_some()
}

fn assignment_ident_suffix(lhs: &[u8]) -> &[u8] {
    let end = lhs
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(0, |last| last + 1);
    let lhs = &lhs[..end];
    let start = lhs
        .iter()
        .rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        .map_or(0, |bad| bad + 1);
    &lhs[start..]
}

fn is_secret_lhs(lhs: &[u8]) -> bool {
    let suffix = assignment_ident_suffix(lhs);
    classify_credential_header(lhs).is_some() || (!suffix.is_empty() && secret_name(suffix))
}

fn credential_name_assignment(
    bytes: &[u8],
    second_end: usize,
    second_tok: &[u8],
    opening_quote: Option<u8>,
) -> bool {
    adjacent_assignment_lhs(second_tok, bytes, second_end, opening_quote).is_some_and(is_secret_lhs)
}

fn next_header_marker(bytes: &[u8], second_end: usize, second_tok: &[u8]) -> bool {
    if second_tok
        .strip_suffix(b":")
        .is_some_and(|head| classify_credential_header(head).is_some())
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
        let after = skip_while(bytes, second_end, |b| b" \t\"'".contains(&b));
        if matches!(bytes.get(after), Some(b':' | b'=')) {
            return true;
        }
    }
    second_tok.windows(3).any(|w| w == b"://".as_slice()) || second_tok == REDACTED.as_bytes()
}

fn is_credential_flag(tok: &[u8]) -> bool {
    const KNOWN: [&[u8]; 6] = [
        b"-u",
        b"--user",
        b"--password",
        b"--passwd",
        b"--proxy-user",
        b"--oauth2-bearer",
    ];
    if KNOWN.contains(&tok) {
        return true;
    }
    if tok.starts_with(b"-u") && !tok.starts_with(b"--") && tok[2..].contains(&b':') {
        return true;
    }
    if tok.starts_with(b"-")
        && let Some(eq) = tok.iter().position(|&b| b == b'=')
        && eq > 0
    {
        let name = &tok[..eq];
        let bare = &name[skip_while(name, 0, |b| b == b'-')..];
        return !bare.is_empty()
            && (KNOWN.contains(&name)
                || classify_credential_header(name).is_some()
                || is_secret_lhs(bare));
    }
    false
}

fn scheme_credential_is_boundary(
    bytes: &[u8],
    cred_end: usize,
    cred_tok: &[u8],
    opening_quote: Option<u8>,
) -> bool {
    cred_tok != REDACTED.as_bytes()
        && (is_credential_flag(cred_tok)
            || next_header_marker(bytes, cred_end, cred_tok)
            || credential_name_assignment(bytes, cred_end, cred_tok, opening_quote))
}

#[derive(Clone, Copy)]
enum CredentialHeader {
    SchemeCarrying,
    BareValue,
    BareKey,
    CookieValue,
}

fn is_cookie_header(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"cookie") || name.eq_ignore_ascii_case(b"set-cookie")
}

fn classify_credential_header(name: impl AsRef<[u8]>) -> Option<CredentialHeader> {
    let name = name.as_ref();
    if name.eq_ignore_ascii_case(b"authorization")
        || name.eq_ignore_ascii_case(b"proxy-authorization")
    {
        Some(CredentialHeader::SchemeCarrying)
    } else if is_cookie_header(name) {
        Some(CredentialHeader::CookieValue)
    } else if [b"-token".as_slice(), b"-key", b"-secret", b"-password"]
        .iter()
        .any(|suffix| ends_with_ignore_ascii_case(name, suffix))
    {
        Some(CredentialHeader::BareValue)
    } else if secret_name(name) {
        Some(CredentialHeader::BareKey)
    } else {
        None
    }
}

fn line_value_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() {
        if matches!(bytes[end], b'\r' | b'\n') {
            match obs_fold_end(bytes, end) {
                Some(next) => end = next,
                None => break,
            }
        } else {
            end += 1;
        }
    }
    end
}

fn is_bare_next_token(byte: u8) -> bool {
    !byte.is_ascii_whitespace() && !b"\"',;})]".contains(&byte) && byte != b'-'
}

fn bare_value_end(bytes: &[u8], start: usize, opening_quote: Option<u8>) -> usize {
    let first_end = header_value_end(bytes, start, opening_quote);
    let all_letters =
        first_end > start && bytes[start..first_end].iter().all(u8::is_ascii_alphabetic);
    let second_start = skip_hspace(bytes, first_end);
    if !(all_letters
        && second_start > first_end
        && bytes
            .get(second_start)
            .is_some_and(|&b| is_bare_next_token(b)))
    {
        return first_end;
    }
    let second_end = header_value_end(bytes, second_start, None);
    let second_tok = &bytes[second_start..second_end];
    if adjacent_assignment(bytes, second_end, second_tok, opening_quote) {
        return first_end;
    }
    if second_tok.eq_ignore_ascii_case(b"bearer") {
        let after = skip_hspace(bytes, second_end);
        if bytes
            .get(after..)
            .is_some_and(|rest| rest.starts_with(REDACTED.as_bytes()))
        {
            return first_end;
        }
        if bytes.get(after).is_some_and(|&b| is_bare_next_token(b)) {
            let third_end = header_value_end(bytes, after, None);
            let third_tok = &bytes[after..third_end];
            if !adjacent_assignment(bytes, third_end, third_tok, opening_quote)
                && !next_header_marker(bytes, third_end, third_tok)
            {
                return third_end;
            }
        }
        return second_end;
    }
    if next_header_marker(bytes, second_end, second_tok) {
        first_end
    } else {
        second_end
    }
}

fn headers<'a>(text: &'a str, trace: Option<&mut Trace>) -> Cow<'a, str> {
    if !text.as_bytes().iter().any(|&b| b == b':' || b == b'=') {
        return Cow::Borrowed(text);
    }
    let mut authority_host_start: Option<usize> = None;
    let trigger = |b: u8| b == b':' || b == b'-' || b == b'_' || b.is_ascii_alphanumeric();
    rewrite_bytes(text, "credential-header", trace, trigger, |bytes, at| {
        if let Some(host_start) = authority_host_start_at(bytes, at) {
            authority_host_start = Some(host_start);
        }
        let name_len = skip_while(bytes, at, |b| {
            b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
        }) - at;
        let quoted_json_key =
            at > 0 && bytes[at - 1] == b'"' && bytes.get(at + name_len) == Some(&b'"');
        let kind = (word_boundary(bytes, at) && name_len > 0 && !quoted_json_key)
            .then(|| classify_credential_header(&bytes[at..at + name_len]))
            .flatten();
        if let Some(kind) = kind {
            let mut start = skip_while(bytes, at + name_len, |b| b" \t\"'".contains(&b));
            let sep = bytes.get(start).copied();
            let spaced = bytes.get(start + 1).is_some_and(|b| b" \t\"'".contains(b));
            let glued = sep == Some(b':')
                && !spaced
                && glued_credential_colon_ok(bytes, at, start, authority_host_start);
            let colon = sep == Some(b':') && (spaced || glued);
            let allowed = match kind {
                CredentialHeader::BareKey => colon,
                _ => sep == Some(b'=') || colon,
            };
            if allowed {
                start += 1;
                let mut opening_quote = None;
                while let Some(&byte) = bytes.get(start) {
                    if !b" \t\"'".contains(&byte) {
                        break;
                    }
                    if byte == b'"' || byte == b'\'' {
                        opening_quote = Some(byte);
                    }
                    start += 1;
                }
                let (s, e) = match kind {
                    CredentialHeader::SchemeCarrying => {
                        scheme_carrying_span(bytes, start, opening_quote)
                    }
                    CredentialHeader::BareValue | CredentialHeader::BareKey => {
                        (start, bare_value_end(bytes, start, opening_quote))
                    }
                    CredentialHeader::CookieValue => (start, line_value_end(bytes, start)),
                };
                if let Some(span) = redact_span(bytes, s, e) {
                    return Ok(span);
                }
            }
        }
        Err(name_len.max(1))
    })
}

fn scan_auth_param_end(bytes: &[u8], pos: usize, opening_quote: Option<u8>) -> usize {
    let end = header_value_end(bytes, pos, opening_quote);
    if end >= pos + 2
        && bytes[end - 2] == b'='
        && bytes[end - 1] == b'\\'
        && bytes.get(end) == Some(&b'"')
    {
        let mut scan = end + 1;
        while scan < bytes.len() {
            let byte = bytes[scan];
            if byte == b'\n' || byte == b'"' {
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
            if after_run == Some(b'\n') && k % 2 == 1 {
                scan += k + 1;
                continue;
            }
            if after_run != Some(b'"') {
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

fn auth_param_eq_at(bytes: &[u8], pos: usize) -> Option<usize> {
    bytes.get(pos).filter(|b| b.is_ascii_alphanumeric())?;
    let i = skip_while(bytes, pos + 1, word_byte);
    (bytes.get(i) == Some(&b'=')).then_some(i)
}

fn auth_param_list_end(bytes: &[u8], mut end: usize, opening_quote: Option<u8>) -> usize {
    loop {
        let comma_pos = skip_hspace(bytes, end);
        if bytes.get(comma_pos) != Some(&b',') {
            break;
        }
        let next_pos = skip_hspace(bytes, comma_pos + 1);
        let Some(eq_at) = auth_param_eq_at(bytes, next_pos) else {
            break;
        };
        let value_is_real = bytes.get(eq_at + 1).is_some_and(|&b| {
            !b.is_ascii_whitespace() && !b",;})]".contains(&b) && Some(b) != opening_quote
        });
        if !value_is_real {
            break;
        }
        end = scan_auth_param_end(bytes, next_pos, opening_quote);
    }
    end
}

fn is_recognized_auth_scheme(token: &[u8]) -> bool {
    const DIGIT_OR_HYPHEN_SCHEMES: &[&[u8]] = &[
        b"oauth2",
        b"aws4-hmac-sha256",
        b"aws4",
        b"scram-sha-256",
        b"scram-sha-512",
    ];
    !token.is_empty()
        && (token.iter().all(u8::is_ascii_alphabetic)
            || DIGIT_OR_HYPHEN_SCHEMES
                .iter()
                .any(|s| token.eq_ignore_ascii_case(s)))
}

fn scheme_carrying_span(
    bytes: &[u8],
    mut start: usize,
    opening_quote: Option<u8>,
) -> (usize, usize) {
    let mut has_scheme = false;
    let scheme_end = skip_while(bytes, start, |b| {
        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
    });
    if scheme_end > start && is_recognized_auth_scheme(&bytes[start..scheme_end]) {
        let cred_start = skip_hspace_fold(bytes, scheme_end);
        if cred_start > scheme_end {
            if let Some(&quote @ (b'"' | b'\'')) = bytes.get(cred_start) {
                let inner_start = cred_start + 1;
                let inner_end = scan_quoted_end(bytes, inner_start, quote);
                if inner_end > inner_start && !is_credential_flag(&bytes[inner_start..inner_end]) {
                    return (inner_start, inner_end);
                }
            }
            if bytes
                .get(cred_start)
                .is_some_and(|b| !b.is_ascii_whitespace() && !b"\"',;})]".contains(b))
            {
                let cred_end = header_value_end(bytes, cred_start, opening_quote);
                if !scheme_credential_is_boundary(
                    bytes,
                    cred_end,
                    &bytes[cred_start..cred_end],
                    opening_quote,
                ) {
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

fn userinfo_token_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    let mut seen_at = false;
    while end < bytes.len() {
        let byte = bytes[end];
        seen_at |= byte == b'@';
        let hard = byte.is_ascii_whitespace()
            || b"?#\"'<>`".contains(&byte)
            || (seen_at && bytes[end..].starts_with(b"://"));
        if hard || (seen_at && b",;})]".contains(&byte)) {
            break;
        }
        end += 1;
    }
    end
}

fn userinfo<'a>(text: &'a str, trace: Option<&mut Trace>) -> Cow<'a, str> {
    if !text.as_bytes().contains(&b'@') {
        return Cow::Borrowed(text);
    }
    let trigger = |b| b == b':' || b == b'/';
    rewrite_bytes(text, "url-userinfo", trace, trigger, |bytes, at| {
        let start = if bytes[at..].starts_with(b"://") {
            at + 3
        } else if bytes[at..].starts_with(b"//")
            && (at == 0
                || (!word_byte(bytes[at - 1]) && !matches!(bytes[at - 1], b'/' | b':' | b'.')))
        {
            at + 2
        } else {
            return Err(1);
        };
        let token = &bytes[start..userinfo_token_end(bytes, start)];
        if let Some(last_at) = token.iter().rposition(|&b| b == b'@')
            && let Some(colon) = token[..last_at].iter().position(|&b| b == b':')
            && !token[..colon].contains(&b'/')
            && !is_path_delimited_port(&token[colon + 1..last_at])
            && let Some(span) = redact_span(bytes, start + colon + 1, start + last_at)
        {
            return Ok(span);
        }
        Err(1)
    })
}

fn is_port(after_colon: &[u8]) -> bool {
    let digits = skip_while(after_colon, 0, |b| b.is_ascii_digit());
    digits > 0 && after_colon.get(digits).is_none_or(|b| b"/?#".contains(b))
}

fn is_path_delimited_port(after_colon: &[u8]) -> bool {
    let digits = skip_while(after_colon, 0, |b| b.is_ascii_digit());
    digits > 0 && after_colon.get(digits).is_some_and(|b| b"/?#".contains(b))
}

fn open_quote_on_line(bytes: &[u8], line_start: usize, pos: usize) -> Option<u8> {
    let mut i = line_start;
    let mut open: Option<u8> = None;
    while i < pos {
        let b = bytes[i];
        let is_apostrophe = b == b'\''
            && i > line_start
            && i + 1 < pos
            && bytes[i - 1].is_ascii_alphanumeric()
            && bytes[i + 1].is_ascii_alphanumeric();
        match open {
            Some(b'"') => {
                if b == b'\\' && i + 1 < pos {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    open = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' && !is_apostrophe {
                    open = None;
                }
            }
            Some(_) => {}
            None => {
                if b == b'"' || (b == b'\'' && !is_apostrophe) {
                    open = Some(b);
                }
            }
        }
        i += 1;
    }
    open
}

fn scan_double_quoted_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && bytes[end] != b'"' && !matches!(bytes[end], b'\n' | b'\r') {
        end += usize::from(
            bytes[end] == b'\\'
                && end + 1 < bytes.len()
                && !matches!(bytes[end + 1], b'\n' | b'\r'),
        ) + 1;
    }
    end.min(bytes.len())
}

fn secret_name(name: &[u8]) -> bool {
    const ENDINGS: [&str; 6] = ["TOKEN", "SECRET", "KEY", "AUTH", "CREDENTIALS", "COOKIE"];
    const WITHIN: [&str; 2] = ["PASS", "PWD"];
    ENDINGS
        .iter()
        .any(|ending| ends_with_ignore_ascii_case(name, ending.as_bytes()))
        || WITHIN
            .iter()
            .any(|within| contains_ignore_ascii_case(name, within.as_bytes()))
}

fn json_keys<'a>(text: &'a str, trace: Option<&mut Trace>) -> Cow<'a, str> {
    if !text.as_bytes().contains(&b':') {
        return Cow::Borrowed(text);
    }
    let trigger = |b| b == b'"';
    rewrite_bytes(text, "json-secret-key", trace, trigger, |bytes, at| {
        let close = skip_while(bytes, at + 1, word_byte);
        if close > at + 1 && bytes.get(close) == Some(&b'"') && secret_name(&bytes[at + 1..close]) {
            let colon = skip_hspace(bytes, close + 1);
            if bytes.get(colon) == Some(&b':') {
                let quote = skip_hspace(bytes, colon + 1);
                if bytes.get(quote) == Some(&b'"') {
                    let value = quote + 1;
                    let end = scan_double_quoted_end(bytes, value);
                    if let Some(span) = redact_span(bytes, value, end) {
                        return Ok(span);
                    }
                }
            }
        }
        Err(1)
    })
}

fn scan_flag_arg(bytes: &[u8], line_start: usize, raw: usize) -> Option<(usize, usize)> {
    let first_q = bytes.get(raw).copied().filter(|b| b"\"'".contains(b));
    let outer_quote = open_quote_on_line(bytes, line_start, raw);
    let mut end = raw;
    let mut first_end = None;
    while end < bytes.len() && !bytes[end].is_ascii_whitespace() && !b";&|)><".contains(&bytes[end])
    {
        if let Some(&q @ (b'"' | b'\'')) = bytes.get(end).filter(|b| b"\"'".contains(b)) {
            if outer_quote == Some(q)
                && (end > raw
                    || bytes
                        .get(raw + 1)
                        .is_none_or(|b| b.is_ascii_whitespace() || b",;})]".contains(b)))
            {
                break;
            }
            let inner_start = end + 1;
            let inner_end = match q {
                b'"' => scan_double_quoted_end(bytes, inner_start),
                _ => skip_while(bytes, inner_start, |b| {
                    b != q && !matches!(b, b'\n' | b'\r')
                }),
            };
            if end > raw && bytes.get(inner_end) != Some(&q) {
                break;
            }
            let close = inner_end + usize::from(bytes.get(inner_end) == Some(&q));
            if first_end.is_none() && end == raw {
                first_end = Some((inner_start, inner_end, close));
            }
            end = close;
        } else if bytes[end] == b'\\'
            && end + 1 < bytes.len()
            && !matches!(bytes[end + 1], b'\n' | b'\r')
        {
            end += 2;
        } else {
            end += 1;
        }
    }
    if first_q.is_some()
        && let Some((s, e, close)) = first_end
        && close == end
    {
        return (e > s).then_some((s, e));
    }
    (end > raw).then_some((raw, end))
}

fn user_pass_secret(bytes: &[u8], s: usize, e: usize) -> Option<(usize, usize)> {
    let colon = bytes[s..e].iter().position(|&b| b == b':')?;
    let secret = s + colon + 1;
    if bytes[secret..e].iter().any(|b| *b == b'"' || *b == b'\'') {
        return Some((s, e));
    }
    (secret < e).then_some((secret, e))
}

fn flags<'a>(text: &'a str, trace: Option<&mut Trace>) -> Cow<'a, str> {
    let trigger = |b| b == b'-';
    let mut scanned = 0usize;
    let mut line_start = 0usize;
    let mut seen_mysql = false;
    let mut seen_mariadb = false;
    rewrite_bytes(text, "credential-flag", trace, trigger, |bytes, at| {
        if at < scanned {
            scanned = 0;
            line_start = 0;
            seen_mysql = false;
            seen_mariadb = false;
        }
        let mut from = scanned;
        while from < at {
            let seg_end = bytes[from..at]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(at, |offset| from + offset);
            let overlap = from.saturating_sub(6).max(line_start);
            let segment = &bytes[overlap..seg_end];
            if !seen_mysql && contains_ignore_ascii_case(segment, b"mysql") {
                seen_mysql = true;
            }
            if !seen_mariadb && contains_ignore_ascii_case(segment, b"mariadb") {
                seen_mariadb = true;
            }
            if seg_end == at {
                break;
            }
            line_start = seg_end + 1;
            seen_mysql = false;
            seen_mariadb = false;
            from = seg_end + 1;
        }
        scanned = at;
        if at == 0 || bytes[at - 1].is_ascii_whitespace() {
            let flag_end = skip_while(bytes, at, |b| !b.is_ascii_whitespace() && b != b'=');
            let flag = &bytes[at..flag_end];
            let next = || -> Option<(usize, usize)> {
                let raw = if bytes.get(flag_end) == Some(&b'=') {
                    flag_end + 1
                } else {
                    skip_while(bytes, flag_end, |b| b == b' ' || b == b'\t')
                };
                (raw > flag_end).then_some(())?;
                scan_flag_arg(bytes, line_start, raw)
            };
            let sshpass = |end: usize| {
                ends_with_ignore_ascii_case(text[line_start..end].trim_end().as_bytes(), b"sshpass")
            };
            let secret = match flag {
                b"-u" | b"--user" | b"--proxy-user" => {
                    next().and_then(|(s, e)| user_pass_secret(bytes, s, e))
                }
                b"--password" | b"--passwd" | b"--oauth2-bearer" => next(),
                b"-p" if sshpass(at) => next(),
                _ if flag.starts_with(b"-u") && !flag.starts_with(b"--") && flag.len() > 2 => {
                    scan_flag_arg(bytes, line_start, at + 2)
                        .and_then(|(s, e)| user_pass_secret(bytes, s, e))
                }
                _ if flag.starts_with(b"-p")
                    && !flag.starts_with(b"--")
                    && (flag.len() > 2 || bytes.get(flag_end) == Some(&b'='))
                    && (seen_mysql || seen_mariadb || (flag.len() > 2 && sshpass(at))) =>
                {
                    scan_flag_arg(bytes, line_start, at + 2)
                }
                _ => None,
            };
            if let Some((s, e)) = secret
                && let Some(span) = redact_span(bytes, s, e)
            {
                return Ok(span);
            }
        }
        Err(1)
    })
}

fn assignments<'a>(text: &'a str, trace: Option<&mut Trace>) -> Cow<'a, str> {
    let trigger = |b| b == b'=';
    rewrite_bytes(text, "secret-assignment", trace, trigger, |bytes, at| {
        let name = assignment_ident_suffix(&bytes[..at]);
        if !name.is_empty() && secret_name(name) {
            let sep = skip_hspace(bytes, at + 1);
            let quote = bytes.get(sep).copied().filter(|b| b"\"'".contains(b));
            let start = sep + usize::from(quote.is_some());
            let end = match quote {
                Some(b'"') => scan_double_quoted_end(bytes, start),
                Some(q) => skip_while(bytes, start, |b| b != q && !matches!(b, b'\n' | b'\r')),
                None => value_end(bytes, start, b"\"',;&"),
            };
            if let Some(span) = redact_span(bytes, start, end) {
                return Ok(span);
            }
        }
        Err(1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_text_passes_through_unallocated_and_unchanged() {
        for text in [
            "engine failed: exit status 1 while reading /tmp/session.log",
            "{\"event\":\"turn_completed\",\"session\":\"s-1\",\"duration_ms\":42}",
            "no credentials here — unicode ünïcödé stays as it is",
            "",
        ] {
            assert_eq!(redact(text), text);
            assert!(
                matches!(run_cow(text, Policy::Log, None), Cow::Borrowed(_)),
                "clean text must stay borrowed through every pass"
            );
            let mut owned = text.to_string();
            let ptr = owned.as_ptr();
            assert!(!redact_in_place(&mut owned));
            assert_eq!(owned.as_ptr(), ptr);
        }
    }

    #[test]
    fn case_insensitive_header_flag_and_assignment_redaction() {
        assert_eq!(
            redact("AuThOrIzAtIoN: Bearer abcdefgh12345678"),
            "AuThOrIzAtIoN: Bearer [redacted]"
        );
        assert_eq!(redact("X-Api-KeY: abc123def"), "X-Api-KeY: [redacted]");
        assert_eq!(
            redact("SSHPASS -p s3cr3t host"),
            "SSHPASS -p [redacted] host"
        );
        assert_eq!(
            redact("MYSQL -uroot -psecret db"),
            "MYSQL -uroot -p[redacted] db"
        );
        assert_eq!(
            redact(r#"{"PassWord": "hunter2"}"#),
            r#"{"PassWord": "[redacted]"}"#
        );
        assert_eq!(redact("api_TOKEN=abc123"), "api_TOKEN=[redacted]");
    }

    #[test]
    fn json_object_key_redaction_keeps_collision_suffixes() {
        let mut clean = serde_json::json!({"event": "turn_completed", "nested": {"k": "v"}});
        let before = clean.clone();
        redact_strings(&mut clean);
        assert_eq!(clean, before);

        let mut value = serde_json::json!({
            "sk-ant-0123456789abcdef": 1,
            "sk-ant-fedcba9876543210": 2,
            "keep": {"sk-ant-0123456789abcdef": "x"},
        });
        redact_strings(&mut value);
        let map = value.as_object().unwrap();
        assert_eq!(map.len(), 3);
        assert_eq!(map["[redacted]"], 1);
        assert_eq!(map["[redacted]#1"], 2);
        assert_eq!(map["keep"]["[redacted]"], "x");
    }

    #[test]
    fn flags_linear_on_long_lines_with_many_dashes_and_across_lines() {
        let start = std::time::Instant::now();
        let many = " -".repeat(100_000);
        assert!(matches!(
            run_cow(&many, Policy::Log, None),
            Cow::Borrowed(_)
        ));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "flags() must stay linear on long lines with many `-` tokens"
        );

        let pad = " -".repeat(20_000);
        let single = format!("{pad} --password=hunter2 {pad}");
        assert_eq!(
            redact(&single),
            format!("{pad} --password=[redacted] {pad}")
        );

        let pad = " -".repeat(10_000);
        let multi = format!("{pad} -u user:secret\n{pad} --password=\"s3cr3t\"\n{pad} -p plain");
        assert_eq!(
            redact(&multi),
            format!("{pad} -u user:[redacted]\n{pad} --password=\"[redacted]\"\n{pad} -p plain")
        );
    }
}
