//! Account home directory lookup from `/etc/passwd` and `tmpfs` mount detection.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::path::{Path, PathBuf};

/// Account home directory and whether it resides on a `tmpfs` mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    /// Canonical home directory path from `/etc/passwd`, or `None` if unavailable.
    pub path: Option<PathBuf>,
    /// Whether the home directory resides on a `tmpfs` mount.
    pub tmpfs: bool,
}

impl Home {
    /// Resolve this process's account home via `/etc/passwd` and `/proc/self/mountinfo` (or `/proc/mounts`).
    #[must_use]
    pub fn of_account() -> Self {
        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
        let mounts = std::fs::read_to_string("/proc/self/mountinfo")
            .ok()
            .map(|t| (t, true))
            .or_else(|| {
                std::fs::read_to_string("/proc/mounts")
                    .ok()
                    .map(|t| (t, false))
            });
        Self::from_parts(
            &passwd,
            crate::current_uid(),
            mounts.as_ref().map(|(t, info)| (t.as_str(), *info)),
        )
    }

    #[must_use]
    pub(crate) fn from_parts(passwd: &str, uid: u32, mounts: Option<(&str, bool)>) -> Self {
        let uid = uid.to_string();
        let path = passwd
            .lines()
            .find_map(|line| {
                let fields: Vec<&str> = line.split(':').collect();
                (fields.len() >= 7 && fields[2] == uid && fields[5].starts_with('/'))
                    .then(|| PathBuf::from(fields[5]))
            })
            .map(|home| std::fs::canonicalize(&home).unwrap_or(home));
        let tmpfs = match (&path, mounts) {
            (Some(home), Some((text, info))) => mount_type(text, info, home) == Some("tmpfs"),
            _ => false,
        };
        Self { path, tmpfs }
    }

    #[must_use]
    pub(crate) fn holds(&self, path: &Path) -> bool {
        self.path.as_ref().is_none_or(|home| path.starts_with(home))
    }

    #[must_use]
    pub(crate) fn refuses(&self, root: &Path, shown: &Path) -> Option<String> {
        if self.tmpfs && self.path.is_some() {
            return None;
        }
        match &self.path {
            None => Some(format!(
                "the account's home is unknown (no /etc/passwd entry for this uid), so {} may be \
                 inside it",
                shown.display()
            )),
            Some(home) if self.holds(root) => Some(format!(
                "{} is inside the account's home {}, where a live loop's roots are",
                shown.display(),
                home.display()
            )),
            Some(_) => None,
        }
    }
}

fn mount_type<'a>(text: &'a str, info: bool, path: &Path) -> Option<&'a str> {
    let mut best: Option<(usize, &str)> = None;
    for line in text.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let parts = if info {
            fields
                .iter()
                .position(|&f| f == "-")
                .and_then(|dash| Some((*fields.get(4)?, *fields.get(dash + 1)?)))
        } else {
            fields.get(1).zip(fields.get(2)).map(|(a, b)| (*a, *b))
        };
        let Some((point, kind)) = parts else {
            continue;
        };
        let point = point.replace("\\040", " ");
        if path.starts_with(&point) && best.is_none_or(|(depth, _)| point.len() >= depth) {
            best = Some((point.len(), kind));
        }
    }
    best.map(|(_, kind)| kind)
}
