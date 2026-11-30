//! The JavaScript readings the action list keeps from the page it replaces
//! (web/src/home.ts before issue #338): what a field is when it is missing
//! or of another type, JavaScript's whitespace, how a number is written in
//! a template string, and `Number.prototype.toFixed`. Each function says
//! which JavaScript expression it stands for.

use serde_json::Value;

/// A character of JavaScript's `\s`, the set `trim()` strips too.
pub(super) fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `text.trim()`.
pub(super) fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `text.trimEnd()`.
pub(super) fn trim_end(text: &str) -> &str {
    text.trim_end_matches(is_space)
}

/// `text.replace(/\s+/g, " ")`.
pub(super) fn collapse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if is_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

/// How many UTF-16 code units `text` is (`text.length`).
pub(super) fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// A field that is a string, empty or not (`typeof v === "string" ? v : …`).
pub(super) fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

/// A field that is a string that is not empty (`optionalText`).
pub(super) fn opt_text(value: Option<&Value>) -> Option<&str> {
    text(value).filter(|text| !text.is_empty())
}

/// A field that is a finite number (`optionalNumber`).
pub(super) fn num(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
}

/// A field that is an array, else none (`Array.isArray(v) ? v : []`).
pub(super) fn list(value: Option<&Value>) -> &[Value] {
    value
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
}

/// A label's one line (web/src/label.ts `line`): its whitespace collapsed
/// and trimmed, none when that leaves nothing.
pub(super) fn line(value: Option<&Value>) -> Option<String> {
    let one = collapse(trim(text(value)?));
    (!one.is_empty()).then_some(one)
}

/// A number as a template string writes it (`${n}`), for the integers the
/// boards carry: `6`, not `6.0`; `-0` as `0`.
pub(super) fn js_num(number: f64) -> String {
    if number == 0.0 {
        return "0".to_string();
    }
    if number.fract() == 0.0 && number.abs() < 1e21 {
        return format!("{number:.0}");
    }
    format!("{number}")
}

/// `String(value)` of a field, `undefined` when it is missing (a fold's
/// group key, web/src/home.ts `foldedDefects`).
pub(super) fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.as_f64().map_or_else(String::new, js_num),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

/// `number.toFixed(digits)`: the exact value rounded half up (of two
/// nearest, the larger), as JavaScript does and Rust's `{:.N}` (half to
/// even) does not.
pub(super) fn to_fixed(number: f64, digits: usize) -> String {
    let (sign, magnitude) = if number < 0.0 {
        ("-", -number)
    } else {
        ("", number)
    };
    if magnitude >= 1e21 {
        return format!("{sign}{}", js_num(magnitude));
    }
    // Every finite f64 has at most 1074 fractional digits: this is exact.
    let exact = format!("{magnitude:.1100}");
    let (whole, fraction) = exact.split_once('.').unwrap_or((exact.as_str(), ""));
    let mut kept: Vec<u8> = whole.bytes().chain(fraction.bytes().take(digits)).collect();
    if fraction
        .as_bytes()
        .get(digits)
        .is_some_and(|digit| *digit >= b'5')
    {
        let mut at = kept.len();
        loop {
            if at == 0 {
                kept.insert(0, b'1');
                break;
            }
            at -= 1;
            if kept[at] == b'9' {
                kept[at] = b'0';
            } else {
                kept[at] += 1;
                break;
            }
        }
    }
    let split = kept.len() - digits;
    let whole = String::from_utf8_lossy(&kept[..split]);
    if digits == 0 {
        return format!("{sign}{whole}");
    }
    let fraction = String::from_utf8_lossy(&kept[split..]);
    format!("{sign}{whole}.{fraction}")
}

/// A millisecond clock as the page's number, exactly (no float cast).
pub(super) fn ms(at: i64) -> f64 {
    let magnitude = at.unsigned_abs();
    let high = u32::try_from(magnitude >> 32).unwrap_or(u32::MAX);
    let low = u32::try_from(magnitude & 0xffff_ffff).unwrap_or(u32::MAX);
    let value = f64::from(high) * 4_294_967_296.0 + f64::from(low);
    if at < 0 { -value } else { value }
}

/// A number for the answer: an integer as an integer, else as it is.
pub(super) fn number(value: f64) -> Value {
    js_num(value)
        .parse::<i64>()
        .map_or_else(|_| Value::from(value), Value::from)
}

/// An optional number for the answer.
pub(super) fn opt_number(value: Option<f64>) -> Value {
    value.map_or(Value::Null, number)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{collapse, js_num, js_string, ms, to_fixed, trim, units};

    #[test]
    fn numbers_read_as_the_page_wrote_them() {
        assert_eq!(js_num(6.0), "6");
        assert_eq!(js_num(-0.0), "0");
        assert_eq!(js_num(1_794_224_000_000.0), "1794224000000");
        assert_eq!(js_num(0.5), "0.5");
        // toFixed rounds an exact half up; Rust's {:.1} would say 5.2.
        assert_eq!(to_fixed(5.25, 1), "5.3");
        assert_eq!(to_fixed(10.5, 0), "11");
        assert_eq!(to_fixed(0.52, 2), "0.52");
        // 1.15 is 1.149999… exactly: down, as JavaScript says.
        assert_eq!(to_fixed(1.15, 1), "1.1");
        assert_eq!(to_fixed(9.96, 1), "10.0");
        assert_eq!(to_fixed(150.0, 0), "150");
        assert_eq!(ms(1_794_224_000_000).to_string(), "1794224000000");
        assert_eq!(ms(-60_000).to_string(), "-60000");
    }

    #[test]
    fn strings_and_spaces_read_as_javascript_reads_them() {
        assert_eq!(trim("\u{feff} a b \u{3000}"), "a b");
        assert_eq!(collapse("a \t\n b"), "a b");
        assert_eq!(units("a😀"), 3);
        assert_eq!(js_string(None), "undefined");
        assert_eq!(js_string(Some(&json!(null))), "null");
        assert_eq!(js_string(Some(&json!(130_068))), "130068");
        assert_eq!(js_string(Some(&json!([1, null, "x"]))), "1,,x");
        assert_eq!(js_string(Some(&json!({"a": 1}))), "[object Object]");
    }
}
