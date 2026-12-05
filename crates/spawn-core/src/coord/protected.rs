//! A protected list (`Invariant::ProtectedPathsUntouched`): the gate's own
//! `<scenarios>/protected` format, read the way `scripts/rsi/gate.sh` reads
//! it, so a path the gate would refuse is refused before any gate runs and in
//! stateless chain verification.
//!
//! One prefix per line; an empty line or one starting with `#` says nothing;
//! a line `!<prefix>` excepts the paths under it from the prefixes (`web/`
//! with `!web/src/`). A prefix is matched as text, not by component, exactly
//! as the gate's `index($0, prefix) == 1` does.

/// A parsed protected-path prefix list (`rsi/scenarios/protected`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedList {
    prefixes: Vec<String>,
    excepted: Vec<String>,
}

impl ProtectedList {
    /// Parse `bytes` as UTF-8 protected-path rules (`<prefix>` or `!<exception>`).
    ///
    /// # Errors
    ///
    /// Returns an error if `bytes` is not valid UTF-8.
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
            // A bare `!` excepts nothing: awk's `index($0, "")` is 0.
            match line.strip_prefix('!') {
                Some("") => {}
                Some(excepted) => list.excepted.push(excepted.to_string()),
                None => list.prefixes.push(line.to_string()),
            }
        }
        Ok(list)
    }

    /// Whether the list protects `path`: it starts with a prefix and with no
    /// matching exception.
    pub fn protects(&self, path: &str) -> bool {
        !self
            .excepted
            .iter()
            .any(|excepted| path.starts_with(excepted.as_str()))
            && self
                .prefixes
                .iter()
                .any(|prefix| path.starts_with(prefix.as_str()))
    }
}
