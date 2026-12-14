//! The mask (objective 117; sync/design-secret-injection.md 3.4 and 5.A;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read, Write};

const SHORTEST_FORM: usize = 6;

const READ_BYTES: usize = 64 * 1024;

/// Every form of every value, longest first under each first byte, and the
pub struct Mask {
    /// `(form, name)`.
    forms: Vec<(Vec<u8>, String)>,
    /// The indexes into `forms` by a form's first byte, longest first.
    by_first: Vec<Vec<usize>>,
    longest: usize,
    /// A match becomes `[<marker>:NAME]`.
    marker: String,
}

fn json_escaped(value: &str, ascii: bool) -> String {
    let mut out = String::new();
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (ascii && !c.is_ascii()) => {
                let mut units = [0_u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn url_encoded(value: &[u8], upper: bool) -> String {
    let mut out = String::new();
    for byte in value {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(*byte));
        } else if upper {
            let _ = write!(out, "%{byte:02X}");
        } else {
            let _ = write!(out, "%{byte:02x}");
        }
    }
    out
}

fn base64(bytes: &[u8], alphabet: &[u8; 64]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..=chunk.len() {
            out.push(alphabet[((n >> (18 - 6 * i)) & 63) as usize]);
        }
    }
    out
}

const STANDARD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL_SAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64_interior(value: &[u8], shift: usize, alphabet: &[u8; 64]) -> Vec<u8> {
    let mut padded = vec![0_u8; shift];
    padded.extend_from_slice(value);
    let encoded = base64(&padded, alphabet);
    let skip = [0, 2, 3][shift];
    let keep = if padded.len().is_multiple_of(3) {
        encoded.len()
    } else {
        encoded.len() - 1
    };
    encoded[skip.min(keep)..keep].to_vec()
}

/// Every form of `value`, each once, none under `SHORTEST_FORM` bytes.
pub fn forms(value: &[u8]) -> Vec<Vec<u8>> {
    let mut all: Vec<Vec<u8>> = vec![value.to_vec()];
    if let Ok(text) = std::str::from_utf8(value) {
        for ascii in [true, false] {
            let escaped = json_escaped(text, ascii);
            all.push(escaped.replace('/', "\\/").into_bytes());
            all.push(escaped.into_bytes());
        }
    }
    for upper in [true, false] {
        all.push(url_encoded(value, upper).into_bytes());
    }
    for shift in 0..3 {
        for alphabet in [STANDARD, URL_SAFE] {
            all.push(base64_interior(value, shift, alphabet));
        }
    }
    let hex = value.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    all.push(hex.to_uppercase().into_bytes());
    all.push(hex.into_bytes());
    let mut seen = std::collections::BTreeSet::new();
    all.retain(|form| form.len() >= SHORTEST_FORM && seen.insert(form.clone()));
    all
}

impl Mask {
    /// The mask of `values`: each value's forms, named; a match is replaced
    pub fn new(values: &[(String, Vec<u8>)], marker: &str) -> Self {
        let mut named: BTreeMap<Vec<u8>, String> = BTreeMap::new();
        for (name, value) in values {
            for form in forms(value) {
                named.entry(form).or_insert_with(|| name.clone());
            }
        }
        let mut forms: Vec<(Vec<u8>, String)> = named.into_iter().collect();
        forms.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        let mut by_first = vec![Vec::new(); 256];
        for (index, (form, _)) in forms.iter().enumerate() {
            by_first[usize::from(form[0])].push(index);
        }
        let longest = forms.first().map_or(0, |(form, _)| form.len());
        Self {
            forms,
            by_first,
            longest,
            marker: marker.to_string(),
        }
    }

    fn at(&self, data: &[u8], at: usize) -> Option<(usize, &str)> {
        let rest = &data[at..];
        self.by_first[usize::from(rest[0])]
            .iter()
            .map(|index| &self.forms[*index])
            .find(|(form, _)| rest.starts_with(form))
            .map(|(form, name)| (form.len(), name.as_str()))
    }

    fn span_end(&self, data: &[u8], start: usize, first: usize, end: bool) -> Option<usize> {
        let mut span_end = first;
        let mut j = start + 1;
        while j < span_end {
            if !end && data.len() - j < self.longest {
                return None;
            }
            if let Some((length, _)) = self.at(data, j) {
                span_end = span_end.max(j + length);
            }
            j += 1;
        }
        Some(span_end)
    }

    /// Mask `data` into `out`, as far as it can decide: all of it at the
    pub fn step(&self, data: &[u8], end: bool, out: &mut Vec<u8>) -> usize {
        let mut at = 0;
        while at < data.len() {
            if !end && data.len() - at < self.longest {
                break;
            }
            if let Some((length, name)) = self.at(data, at) {
                let Some(span_end) = self.span_end(data, at, at + length, end) else {
                    break;
                };
                out.extend_from_slice(format!("[{}:{name}]", self.marker).as_bytes());
                at = span_end;
            } else {
                out.push(data[at]);
                at += 1;
            }
        }
        at
    }

    /// `data` masked whole.
    pub fn bytes(&self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        self.step(data, true, &mut out);
        out
    }

    /// `text` masked whole.
    pub fn text(&self, text: &str) -> String {
        String::from_utf8_lossy(&self.bytes(text.as_bytes())).into_owned()
    }

    /// `input` to `output` through the mask, as it streams: the last bytes
    pub fn stream(&self, input: &mut impl Read, output: &mut impl Write) -> std::io::Result<()> {
        let mut held: Vec<u8> = Vec::new();
        let mut buffer = vec![0_u8; READ_BYTES];
        let mut out = Vec::new();
        loop {
            let read = match input.read(&mut buffer) {
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            held.extend_from_slice(&buffer[..read]);
            out.clear();
            let taken = self.step(&held, read == 0, &mut out);
            held.drain(..taken);
            output.write_all(&out)?;
            output.flush()?;
            if read == 0 {
                return Ok(());
            }
        }
    }
}
