//! The unit's `EnvironmentFile=` as a SIGHUP reload reads it again
//! (`spawn serve`, its `--ipc` core and `spawn-node-gateway`), parsed,
//! never sourced, and only where systemd would read the same assignments.
//!
//! systemd's own grammar is wider: a quoted value may run over several
//! lines, a trailing `\` continues a line (a comment's too), backslashes
//! escape, and a carriage return ends a line. A reader that takes such a
//! file a line at a time can see an assignment systemd never made (a
//! `SPAWN_SERVE_SSE_SLOTS=1` line inside another key's quoted value). And
//! systemd takes everything before the `=` (its spaces and tabs at either
//! end aside) for the name, then drops an assignment whose name is not one:
//! `export NAME=value` changes nothing at a restart. So this reader takes a
//! narrow grammar and refuses the whole file at the first line outside it,
//! before any setting changes:
//!
//! - a blank line, or one whose first other character is `#` or `;`, says
//!   nothing, unless it ends in `\`;
//! - every other line is `NAME=value`, with a `NAME` of ASCII letters,
//!   digits and `_` (not starting with a digit): no `export`;
//! - no line, a comment's included, holds a NUL or another control
//!   character but a tab (systemd refuses a file with a NUL whole), or a
//!   Unicode noncharacter (systemd drops an assignment holding one);
//! - a value is bare, or wholly inside one pair of `"` or `'` on its line,
//!   and holds no backslash and no quote of either kind besides that pair;
//! - whitespace is systemd's, spaces and tabs: around the line, the name
//!   and the value it is dropped, as systemd drops it; any other (a
//!   no-break space) is part of what it is next to, so it fails the name.
//!
//! Nothing is expanded, so no value is ever run. An error names the line's
//! number and the rule it breaks, never the line, the file's path or a
//! value: what a reload says goes to the journal and to `STATUS=`.

use std::collections::BTreeMap;
use std::path::Path;

/// The assignments of the file at `path` ([`parse`]). An error names the
/// rule, never the path or a value: `cannot be read (NotFound)`, `line 3:
/// ...`.
pub fn read(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot be read ({:?})", error.kind()))?;
    parse(&text)
}

/// The assignments of `text` (module doc), or the first line that breaks
/// the grammar.
pub fn parse(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut vars = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let said = line_says(line).map_err(|rule| format!("line {number}: {rule}"))?;
        if let Some((name, value)) = said {
            vars.insert(name.to_string(), value.to_string());
        }
    }
    Ok(vars)
}

/// systemd's whitespace in an environment file, a line's end aside.
const BLANK: [char; 2] = [' ', '\t'];

/// One line's assignment (none for a blank line or a comment), or the rule
/// it breaks.
fn line_says(line: &str) -> Result<Option<(&str, &str)>, &'static str> {
    // Before a comment is skipped: systemd refuses a file holding a NUL
    // before it reads any line, and a comment says nothing only to it.
    if line.contains('\r') {
        return Err("a carriage return inside a line is not read (systemd ends a line there)");
    }
    if line.chars().any(|c| c.is_control() && c != '\t') {
        return Err(
            "a NUL or other control character but a tab is not read, not even in a comment",
        );
    }
    if line.chars().any(is_unicode_noncharacter) {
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
    if !is_name(name) {
        return Err("a name is ASCII letters, digits and `_`, not starting with a digit");
    }
    Ok(Some((name, unquoted(value.trim_start_matches(BLANK))?)))
}

/// A Unicode noncharacter: U+FDD0..=U+FDEF, and the last two code points of
/// every plane (U+FFFE, U+FFFF, ..., U+10FFFF). Rust reads one as UTF-8;
/// systemd's `unichar_is_valid` does not, and drops the assignment.
fn is_unicode_noncharacter(c: char) -> bool {
    let code = u32::from(c);
    (0xFDD0..=0xFDEF).contains(&code) || (code & 0xFFFE) == 0xFFFE
}

fn is_name(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|first| !first.is_ascii_digit())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// `value` without its one pair of quotes, or the rule it breaks.
fn unquoted(value: &str) -> Result<&str, &'static str> {
    let inner = match value.as_bytes().first() {
        Some(&quote @ (b'"' | b'\'')) => {
            let rest = &value[1..];
            rest.strip_suffix(char::from(quote)).ok_or(
                "a quoted value must close on its own line (multi-line values are not read)",
            )?
        }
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

#[cfg(test)]
mod tests {
    use super::{is_unicode_noncharacter, parse, read};

    #[test]
    fn the_narrow_grammar_is_read_and_nothing_in_it_is_expanded() {
        let vars = parse(
            "# comment\n; also one\n \t# a \\ inside\n\n  A=1\nB \t= \t\"two words\" \t\nC='$(touch /tmp/x)'\n\
             D=\nE=postgres://u@h/db?options=-csearch_path%3Dx\r\n",
        )
        .expect("the narrow grammar");
        assert_eq!(vars.get("A").map(String::as_str), Some("1"));
        assert_eq!(vars.get("B").map(String::as_str), Some("two words"));
        assert_eq!(vars.get("C").map(String::as_str), Some("$(touch /tmp/x)"));
        assert_eq!(vars.get("D").map(String::as_str), Some(""));
        assert_eq!(
            vars.get("E").map(String::as_str),
            Some("postgres://u@h/db?options=-csearch_path%3Dx")
        );
        assert_eq!(vars.len(), 5);
    }

    /// A line systemd reads as part of another key's value is never taken
    /// for an assignment: the whole file is refused, naming the line.
    #[test]
    fn a_multiline_quoted_value_is_refused_not_split_into_assignments() {
        for (text, line) in [
            ("A=1\nB=\"first\nSPAWN_SERVE_SSE_SLOTS=1\nlast\"\n", 2),
            ("A='first\nSPAWN_SERVE_SSE_SLOTS=1'\n", 1),
            ("A=one \\\nSPAWN_SERVE_SSE_SLOTS=1\n", 1),
            ("A=1\nB=\"esc\\\"aped\"\n", 2),
            ("A=it's\n", 1),
            ("A=1\nnot an assignment\n", 2),
            ("1A=1\n", 1),
            ("=1\n", 1),
            (
                "A=1\n# a comment systemd continues \\\nSPAWN_SERVE_SSE_SLOTS=1\n",
                2,
            ),
            ("A=1\rSPAWN_SERVE_SSE_SLOTS=1\n", 1),
            ("A=first\u{7}\n", 1),
        ] {
            let error = parse(text).expect_err(text);
            assert!(
                error.starts_with(&format!("line {line}: ")),
                "{text:?}: {error}"
            );
            assert!(
                !error.contains("SPAWN_SERVE_SSE_SLOTS") && !error.contains("first"),
                "the rule, never the line: {error}"
            );
        }
    }

    /// systemd takes all before the `=` for the name (its spaces and tabs
    /// at either end aside) and drops the assignment when that is no name:
    /// `export VAR=val`, or a name next to a whitespace systemd does not
    /// strip, would change a live setting a restart then ignores.
    #[test]
    fn an_assignment_systemd_would_drop_is_refused() {
        for text in [
            "export SPAWN_SERVE_SSE_SLOTS=1\n",
            "  export\tSPAWN_SERVE_SSE_SLOTS=1\n",
            "export  SPAWN_SERVE_SSE_SLOTS = \"1\"\n",
            "SPAWN_SERVE_SSE_SLOTS\u{a0}=1\n",
            "\u{a0}SPAWN_SERVE_SSE_SLOTS=1\n",
            "A B=1\n",
        ] {
            let error = parse(text).expect_err(text);
            assert!(error.starts_with("line 1: "), "{text:?}: {error}");
            assert!(
                !error.contains("SPAWN_SERVE_SSE_SLOTS"),
                "the rule, never the line: {error}"
            );
        }
        let error = parse("export SPAWN_SERVE_SSE_SLOTS=1\n").expect_err("export");
        assert!(error.contains("`export` is not read"), "{error}");
        let vars = parse("exported=1\nexport_A=2\n").expect("names that start with export");
        assert_eq!(vars.get("exported").map(String::as_str), Some("1"));
        assert_eq!(vars.get("export_A").map(String::as_str), Some("2"));
    }

    /// systemd refuses a file holding a NUL before reading any line: a NUL
    /// (or another control character) in a comment refuses the whole file
    /// here too, so the valid assignment after it is never taken.
    #[test]
    fn a_nul_in_a_comment_refuses_the_whole_file() {
        for text in [
            "# a note\u{0} SPAWN_SERVE_SSE_SLOTS=9\nSPAWN_SERVE_SSE_SLOTS=1\n",
            "; a note\u{1b}[2J\nSPAWN_SERVE_SSE_SLOTS=1\n",
            "A=1\n\u{0}\nSPAWN_SERVE_SSE_SLOTS=1\n",
        ] {
            let error = parse(text).expect_err(text);
            assert!(
                error.starts_with("line ") && error.contains("control character"),
                "{text:?}: {error}"
            );
            assert!(
                !error.contains("SPAWN_SERVE_SSE_SLOTS") && !error.contains("note"),
                "the rule, never the line: {error}"
            );
        }
        assert_eq!(
            parse("# a note\twith a tab\nA=1\n").map(|vars| vars.len()),
            Ok(1),
            "a tab is whitespace, in a comment too"
        );
    }

    /// systemd drops an assignment whose value holds a Unicode
    /// noncharacter, which Rust reads as UTF-8: one anywhere, a comment's
    /// included, refuses the whole file, naming the rule and never the line.
    #[test]
    fn a_unicode_noncharacter_refuses_the_whole_file() {
        for c in ['\u{FDD0}', '\u{FDEF}', '\u{FFFE}', '\u{FFFF}', '\u{10FFFF}'] {
            for text in [
                format!("A=v4lue{c}x9\nSPAWN_SERVE_SSE_SLOTS=1\n"),
                format!("# hid{c}den9\nSPAWN_SERVE_SSE_SLOTS=1\n"),
            ] {
                let error = parse(&text).expect_err(&text);
                assert!(
                    error.starts_with("line 1: ") && error.contains("noncharacter"),
                    "{text:?}: {error}"
                );
                assert!(
                    !error.contains("v4lue")
                        && !error.contains("den9")
                        && !error.contains(c)
                        && !error.contains("SPAWN_SERVE_SSE_SLOTS"),
                    "the rule, never the line: {error}"
                );
            }
        }
        for c in ['\u{FDCF}', '\u{FDF0}', '\u{FFFD}', '\u{1FFFD}', '\u{e9}'] {
            assert!(!is_unicode_noncharacter(c), "{c:?}");
        }
        assert_eq!(
            parse("A=caf\u{e9}\n").map(|vars| vars.len()),
            Ok(1),
            "other non-ASCII text is read"
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_is_named_by_kind_never_by_path() {
        let path = std::path::Path::new("/nonexistent/s3cr3t-dir/spawn.env");
        let error = read(path).expect_err("no such file");
        assert_eq!(error, "cannot be read (NotFound)");
    }
}
