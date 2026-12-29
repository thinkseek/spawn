//! A protected list (`Invariant::ProtectedPathsUntouched`): the gate's own

/// A parsed protected-path prefix list (`rsi/scenarios/protected`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedList {
    prefixes: Vec<String>,
    excepted: Vec<String>,
}

impl ProtectedList {
    /// Parse `bytes` as UTF-8 protected-path rules (`<prefix>` or `!<exception>`).
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(|_| "a protected list is UTF-8 text")?;
        let mut list = Self {
            prefixes: Vec::new(),
            excepted: Vec::new(),
        };
        for line in text.split(['\n', '\r', '\u{2028}', '\u{2029}', '\u{0085}']) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            match line.strip_prefix('!') {
                Some("") => {}
                Some(excepted) => {
                    validate_rule(line, excepted)?;
                    list.excepted.push(excepted.to_string());
                }
                None => {
                    validate_rule(line, line)?;
                    list.prefixes.push(line.to_string());
                }
            }
        }
        Ok(list)
    }

    /// Whether the list protects `path`: it starts with a prefix and with no
    pub fn protects(&self, path: &str) -> bool {
        !self.excepted.iter().any(|rule| covers(rule, path))
            && self.prefixes.iter().any(|rule| covers(rule, path))
    }
}

fn validate_rule(line: &str, rule: &str) -> Result<(), String> {
    if rule.is_empty() {
        return Err(format!("protected list rule {line:?} has an empty path"));
    }
    if rule.chars().any(char::is_control) {
        return Err(format!(
            "protected list rule {line:?} contains a control character"
        ));
    }
    if rule.trim() != rule || rule.trim().is_empty() {
        return Err(format!(
            "protected list rule {line:?} has leading or trailing whitespace"
        ));
    }
    let path = rule.strip_suffix('/').unwrap_or(rule);
    if path.is_empty() {
        return Err(format!(
            "protected list rule {line:?} has no path component"
        ));
    }
    for component in path.split('/') {
        if component.is_empty() {
            return Err(format!(
                "protected list rule {line:?} has an empty path component"
            ));
        }
        if component == "." || component == ".." {
            return Err(format!(
                "protected list rule {line:?} contains a `.` or `..` component"
            ));
        }
    }
    Ok(())
}

fn covers(rule: &str, path: &str) -> bool {
    if rule.ends_with('/') {
        path.starts_with(rule)
    } else {
        path == rule
            || path
                .strip_prefix(rule)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

#[cfg(test)]
mod tests {
    use super::ProtectedList;

    #[test]
    fn bare_cr_and_unicode_line_separators_split_rules() {
        for bytes in [
            b"web/\r!web/index.html\rscripts/\r".as_slice(),
            "web/\u{2028}!web/index.html\u{2029}scripts/\u{0085}".as_bytes(),
        ] {
            let list = ProtectedList::parse(bytes).expect("parse");
            assert!(list.protects("web/other.html"));
            assert!(!list.protects("web/index.html"));
            assert!(list.protects("scripts/gate.sh"));
        }
    }

    #[test]
    fn malformed_rules_are_rejected_instead_of_failing_open() {
        for bytes in [
            b"web/\n../secret\n".as_slice(),
            b"web/\n.\n",
            b"/etc/passwd\n",
            b"web//x\n",
            b"web/\nbad\0path\n",
            b"web/\nbad\x1b[31m\n",
            b"web/\n\tindented\n",
            b"web/\n   \n",
            b"!../secret\n",
        ] {
            assert!(ProtectedList::parse(bytes).is_err(), "{bytes:?}");
        }
        let list = ProtectedList::parse(b"web/\n!\n").expect("bare ! tolerance stays");
        assert!(list.protects("web/x"));
    }
}
