//! ADR-013 production source hygiene scanner (`SPAWN_*_TEST*` env tokens).

use super::path::RepoPath;

/// Scan `content` of `path` for any `SPAWN_*_TEST*` environment token in production code.
pub fn find_test_env_in_production(path: &RepoPath, content: &str) -> Option<String> {
    if is_documentation_path(path)
        || crate::path_role::classify_path(path.as_str()).is_exempt_from_adr013_scan()
    {
        return None;
    }
    let ext = std::path::Path::new(path.as_str())
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_ascii_lowercase);
    if ext.as_deref() == Some("rs") {
        return scan_rust(content);
    }
    // Comment stripping only replaces comments, so it can never synthesize a `SPAWN_` token.
    if !content.contains("SPAWN_") {
        return None;
    }
    let stripped = match ext.as_deref() {
        Some("sh" | "bash" | "go" | "py" | "sql") => {
            strip_comments(content, ext.as_deref().unwrap_or_default())
        }
        // JS/TS regex literals can contain `/*` or `//` inside `[...]`; fail
        // closed by scanning the raw source (and likewise for unknown types).
        _ => return first_test_env_token(content),
    };
    first_test_env_token(&stripped)
}
/// Whether `path` is non-executable documentation exempt from production scanning.
pub fn is_documentation_path(path: &RepoPath) -> bool {
    crate::path_role::classify_path(path.as_str()).is_documentation()
}
/// Whether `path` is a known non-UTF-8 binary asset exempt from UTF-8 checks.
pub fn is_pure_binary_asset(path: &RepoPath) -> bool {
    crate::path_role::classify_path(path.as_str()).is_binary_asset()
}
fn sql_dollar_tag_end(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    if b.get(j) == Some(&b'$') {
        return Some(j + 1);
    }
    if b.get(j)
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
    {
        j += 1;
        while b
            .get(j)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        {
            j += 1;
        }
        if b.get(j) == Some(&b'$') {
            return Some(j + 1);
        }
    }
    None
}
fn strip_comments(src: &str, lang: &str) -> String {
    let b = src.as_bytes();
    let (mut out, mut last, mut i) = (String::with_capacity(src.len()), 0usize, 0usize);
    while i < b.len() {
        if lang == "py" && (b[i..].starts_with(b"\"\"\"") || b[i..].starts_with(b"'''")) {
            let q = &b[i..i + 3];
            i += 3;
            while i < b.len() && !b[i..].starts_with(q) {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 3).min(b.len());
            continue;
        }
        if lang == "sql"
            && b[i] == b'$'
            && let Some(tag_end) = sql_dollar_tag_end(b, i)
        {
            let tag = &b[i..tag_end];
            let mut j = tag_end;
            while j + tag.len() <= b.len() && &b[j..j + tag.len()] != tag {
                j += 1;
            }
            i = if j + tag.len() <= b.len() {
                j + tag.len()
            } else {
                b.len()
            };
            continue;
        }
        let q = b[i];
        if matches!(q, b'"' | b'\'' | b'`') && !(q == b'`' && lang == "sql") {
            let esc = match (lang, q) {
                ("sh" | "bash", _) => matches!(q, b'"' | b'`'),
                ("sql", _) => q == b'"',
                ("go", b'`') => false,
                _ => true,
            };
            let stop = lang == "py" && q != b'`';
            i += 1;
            while i < b.len() && !(stop && b[i] == b'\n') && b[i] != q {
                i += if esc && b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            continue;
        }
        let slash = matches!(lang, "go" | "sql") && b.get(i.wrapping_sub(1)) != Some(&b'\\');
        let end = if slash && b[i..].starts_with(b"/*") {
            src[i + 2..].find("*/").map(|r| i + 4 + r)
        } else if slash
            && (b[i..].starts_with(b"//") || (lang == "sql" && b[i..].starts_with(b"--")))
            || (lang == "py" && q == b'#')
            || (matches!(lang, "sh" | "bash")
                && q == b'#'
                && (i == 0 || b" \t\n;&|(".contains(&b[i - 1])))
        {
            Some(src[i..].find('\n').map_or(b.len(), |k| i + k))
        } else {
            None
        };
        let Some(end) = end else {
            i += 1;
            continue;
        };
        out.push_str(&src[last..i]);
        out.push(' ');
        last = end;
        i = end.max(i + 1);
    }
    out.push_str(&src[last..]);
    out
}
#[derive(Clone, Copy, PartialEq)]
enum U<'a> {
    Str(&'a str, bool),
    P(u8),
    T(&'a str),
}
fn unit(src: &str, mut i: usize) -> Option<(U<'_>, usize)> {
    let b = src.as_bytes();
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            return None;
        }
        if b[i..].starts_with(b"//") {
            i = src[i..].find('\n').map_or(b.len(), |k| i + k);
        } else if b[i..].starts_with(b"/*") {
            let Some(end) = src[i + 2..].find("*/") else {
                return Some((U::T(&src[i..]), b.len()));
            };
            i += 4 + end;
        } else {
            break;
        }
    }
    let start = i;
    let raw = (b[i] == b'r' || (matches!(b[i], b'b' | b'c') && b.get(i + 1) == Some(&b'r')))
        .then(|| i + 1 + usize::from(b[i] != b'r'));
    if let Some(base) = raw {
        let hashes = b[base..].iter().take_while(|&&c| c == b'#').count();
        let open = base + hashes;
        if b.get(open) == Some(&b'"') {
            let close = format!("\"{}", "#".repeat(hashes));
            let end = src[open + 1..]
                .find(&close)
                .map_or(b.len(), |k| open + 1 + k + close.len());
            return Some((U::T(&src[start..end]), end));
        }
    }
    if b[i] == b'\'' || (b[i] == b'b' && b.get(i + 1) == Some(&b'\'')) {
        let mut j = i + 1 + usize::from(b[i] == b'b');
        if b.get(j) == Some(&b'\\') {
            j += 2;
            while j < b.len() && b[j] != b'\'' && b[j] != b'\n' {
                j += 1;
            }
        } else if let Some(ch) = src[j..].chars().next().filter(|&c| c != '\'' && c != '\n') {
            j += ch.len_utf8();
        }
        let end = if b.get(j) == Some(&b'\'') {
            j + 1
        } else {
            i + 1
        };
        return Some((U::T(&src[start..end]), end));
    }
    if b[i] == b'"' || (matches!(b[i], b'b' | b'c') && b.get(i + 1) == Some(&b'"')) {
        let mut j = i + 1 + usize::from(b[i] != b'"');
        while j < b.len() && b[j] != b'"' {
            j += if b[j] == b'\\' { 2 } else { 1 };
        }
        let closed = j < b.len();
        let end = (j + 1).min(b.len());
        return Some((U::Str(&src[start..end], closed), end));
    }
    let base = if b[i..].starts_with(b"r#") { i + 2 } else { i };
    let rest = &src[base..];
    if rest
        .chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_')
    {
        let end = base
            + rest
                .char_indices()
                .find(|(_, c)| !c.is_alphanumeric() && *c != '_')
                .map_or(rest.len(), |(k, _)| k);
        return Some((U::T(&src[start..end]), end));
    }
    let c = b[i];
    let end = i + src[i..].chars().next().map_or(1, char::len_utf8);
    if b"#!,;{}()[]".contains(&c) {
        return Some((U::P(c), end));
    }
    Some((U::T(&src[start..end]), end))
}
fn cfg_pred(s: &str) -> bool {
    if s == "test" {
        return true;
    }
    let Some((kw, rest)) = s.split_once('(') else {
        return false;
    };
    let Some(inner) = rest.strip_suffix(')') else {
        return false;
    };
    let cleaned: String = inner.split('"').step_by(2).collect();
    let args: Vec<&str> = cleaned.split(',').filter(|a| !a.is_empty()).collect();
    match kw {
        "all" => args.iter().any(|a| cfg_pred(a)),
        "any" => !args.is_empty() && args.iter().all(|a| cfg_pred(a)),
        _ => false,
    }
}
fn skip_rust_item(src: &str, mut i: usize) -> usize {
    let mut depth = 0usize;
    while let Some((u, next)) = unit(src, i) {
        i = next;
        match u {
            U::P(b'(' | b'[' | b'{') => depth += 1,
            U::P(b')' | b']') => depth = depth.saturating_sub(1),
            U::P(b'}') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i;
                }
            }
            U::P(b';') if depth == 0 => return i,
            _ => {}
        }
    }
    i
}
fn cfg_attr_end(src: &str, after_hash: usize) -> Option<(bool, usize)> {
    let (first, next) = unit(src, after_hash)?;
    let inner = first == U::P(b'!');
    let (bracket, mut j) = unit(src, if inner { next } else { after_hash })?;
    if bracket != U::P(b'[') {
        return None;
    }
    let start = j;
    while let Some((u, next)) = unit(src, j) {
        if u == U::P(b']') {
            let attr: String = src[start..j]
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            let is_test = attr
                .strip_prefix("cfg(")
                .and_then(|r| r.strip_suffix(')'))
                .is_some_and(cfg_pred);
            return is_test.then_some((inner, next));
        }
        j = next;
    }
    None
}
fn scan_rust_string(text: &str, closed: bool) -> Option<String> {
    first_test_env_token(text)
        .or_else(|| (!closed).then(|| "<unclosed_rust_string>".to_string()))
        .or_else(|| {
            text.contains('\\').then(|| match decode_rust_string(text) {
                Ok(decoded) => first_test_env_token(&decoded).unwrap_or_default(),
                Err(()) => "<malformed_rust_string_escape>".to_string(),
            })
        })
        .filter(|s| !s.is_empty())
}
fn scan_rust(src: &str) -> Option<String> {
    let (mut i, mut depth) = (0usize, 0usize);
    while let Some((u, next)) = unit(src, i) {
        if let U::P(b'#') = u
            && let Some((inner, end)) = cfg_attr_end(src, next)
        {
            if !inner {
                i = skip_rust_item(src, end);
                continue;
            }
            if depth == 0 {
                return None;
            }
            let target = depth;
            let mut j = end;
            while let Some((tok, nj)) = unit(src, j) {
                match tok {
                    U::P(b'{') => depth += 1,
                    U::P(b'}') => depth -= 1,
                    _ => {}
                }
                j = nj;
                if depth < target {
                    break;
                }
            }
            i = j;
            continue;
        }
        if let U::P(b'{') = u {
            depth += 1;
        } else if let U::P(b'}') = u {
            depth = depth.saturating_sub(1);
        }
        let found = match u {
            U::Str(s, closed) => scan_rust_string(s, closed),
            U::T(t) => first_test_env_token(t),
            U::P(_) => None,
        };
        if let Some(found) = found {
            return Some(found);
        }
        i = next;
    }
    None
}
fn decode_rust_string(raw: &str) -> Result<String, ()> {
    let body = raw
        .trim_start_matches(['b', 'c', '"'])
        .strip_suffix('"')
        .ok_or(())?;
    let mut out = String::new();
    let mut it = body.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let esc = it.next().ok_or(())?;
        let ch = match esc {
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            '0' => '\0',
            '\\' | '"' | '\'' => esc,
            'x' => {
                let mut digit = || it.next().ok_or(())?.to_digit(16).ok_or(());
                char::from_u32(digit()? * 16 + digit()?).ok_or(())?
            }
            'u' => {
                it.next().filter(|&c| c == '{').ok_or(())?;
                let mut digits = String::new();
                while let Some(c) = it.next_if(|&c| c != '}') {
                    if c != '_' {
                        digits.push(c);
                    }
                }
                it.next().filter(|&c| c == '}').ok_or(())?;
                if digits.len() > 6 {
                    return Err(());
                }
                let v = u32::from_str_radix(&digits, 16).map_err(|_| ())?;
                char::from_u32(v).ok_or(())?
            }
            '\n' | '\r' => {
                while it.next_if(|c| c.is_whitespace()).is_some() {}
                continue;
            }
            _ => return Err(()),
        };
        out.push(ch);
    }
    Ok(out)
}
fn first_test_env_token(text: &str) -> Option<String> {
    text.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .find(|token| {
            token.starts_with("SPAWN_")
                && (token.contains("_TEST_") || token.ends_with("_TEST"))
                && token
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::find_test_env_in_production;
    use crate::coord::RepoPath;

    #[test]
    fn braced_cfg_test_module_does_not_hide_following_production_env_ref() {
        let src = "#[cfg(test)]\n\
mod tests {\n\
    const KEY: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n\
    fn braces() { let _ = \"}\"; }\n\
}\n\
pub fn run() { let _ = std::env::var(\"SPAWN_GATE_TEST_PG_FAIL\"); }\n";
        let path = RepoPath::new("crates/spawn-cli/src/integrate.rs").expect("path");
        assert_eq!(
            find_test_env_in_production(&path, src).as_deref(),
            Some("SPAWN_GATE_TEST_PG_FAIL")
        );
    }

    #[test]
    fn cfg_test_module_containing_only_test_refs_stays_clean() {
        let src = "pub fn run() -> bool { true }\n\
#[cfg(test)]\n\
mod tests {\n\
    const KEY: &str = \"SPAWN_GATE_TEST_PG_FAIL\";\n\
    mod nested { const OTHER: &str = \"SPAWN_OTHER_TEST_DB\"; }\n\
}\n";
        let path = RepoPath::new("crates/spawn-cli/src/integrate.rs").expect("path");
        assert_eq!(find_test_env_in_production(&path, src), None);
    }
}
