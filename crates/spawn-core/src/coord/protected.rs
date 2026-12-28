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
        for line in text.split('\n') {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            match line.strip_prefix('!') {
                Some("") => {}
                Some(excepted) => list.excepted.push(excepted.to_string()),
                None => list.prefixes.push(line.to_string()),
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
