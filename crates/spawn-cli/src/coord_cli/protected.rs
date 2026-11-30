//! A protected list (`Invariant::ProtectedPathsUntouched`): the gate's
//! own `<scenarios>/protected` format, read the way `scripts/rsi/gate.sh`
//! reads it, so a path the gate would refuse is refused before any gate
//! runs, and no other.
//!
//! One prefix per line; an empty line or one starting with `#` says
//! nothing; a line `!<prefix>` excepts the paths under it from the prefixes
//! (`web/` with `!web/src/`). A prefix is matched as text, not by component,
//! exactly as the gate's `index($0, prefix) == 1` does. The list a contract
//! names is addressed by the sha256 of its bytes, the digest D6 gives the
//! same file in a tree, so the copy in the scenarios directory and the copy
//! in the context store are one object.

/// A parsed protected list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProtectedList {
    prefixes: Vec<String>,
    excepted: Vec<String>,
}

impl ProtectedList {
    /// The list `bytes` hold, refused unless they are UTF-8.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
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

    /// Whether the list protects `path`: it starts with a prefix and with
    /// no exception.
    pub(crate) fn protects(&self, path: &str) -> bool {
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
