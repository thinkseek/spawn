//! Strict parser for systemd `EnvironmentFile=` files reloaded on SIGHUP.

use std::collections::BTreeMap;
use std::path::Path;

/// Read and parse `path`; errors report only I/O kind or line/rule (never paths or values).
pub fn read(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("cannot be read ({:?})", e.kind()))?;
    parse(&text)
}

/// Parse `text` under the strict systemd-compatible `NAME=value` subset.
pub fn parse(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut vars = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        if let Some((name, value)) =
            line_says(line).map_err(|rule| format!("line {}: {rule}", index + 1))?
        {
            vars.insert(name.to_string(), value.to_string());
        }
    }
    Ok(vars)
}

const BLANK: [char; 2] = [' ', '\t'];

fn line_says(line: &str) -> Result<Option<(&str, &str)>, &'static str> {
    if line.contains('\r') {
        return Err("a carriage return inside a line is not read (systemd ends a line there)");
    }
    if line.chars().any(|c| c.is_control() && c != '\t') {
        return Err(
            "a NUL or other control character but a tab is not read, not even in a comment",
        );
    }
    if line.chars().any(|c| {
        let code = u32::from(c);
        (0xFDD0..=0xFDEF).contains(&code) || (code & 0xFFFE) == 0xFFFE
    }) {
        return Err("a Unicode noncharacter is not read, not even in a comment");
    }
    let line = line.trim_matches(BLANK);
    if line.ends_with('\\') {
        return Err("a line continued with `\\` is not read (one assignment per line)");
    }
    if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
        return Ok(None);
    }
    let (name, value) = line
        .split_once('=')
        .ok_or("not `NAME=value` (and not a comment)")?;
    let name = name.trim_end_matches(BLANK);
    if name
        .strip_prefix("export")
        .is_some_and(|rest| rest.starts_with(BLANK))
    {
        return Err("`export` is not read (systemd takes `export NAME` for the name and drops it)");
    }
    if name.bytes().next().is_none_or(|b| b.is_ascii_digit())
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err("a name is ASCII letters, digits and `_`, not starting with a digit");
    }
    Ok(Some((name, unquoted(value.trim_start_matches(BLANK))?)))
}

fn unquoted(value: &str) -> Result<&str, &'static str> {
    let inner = match value.as_bytes().first() {
        Some(&quote @ (b'"' | b'\'')) => value[1..]
            .strip_suffix(char::from(quote))
            .ok_or("a quoted value must close on its own line (multi-line values are not read)")?,
        _ => value,
    };
    if inner.contains('\\') {
        return Err("a backslash is not read (systemd would unescape it)");
    }
    if inner.contains(['"', '\'']) {
        return Err("a quote is only read as the one pair around a value");
    }
    Ok(inner)
}
