#![cfg(test)]

//! Minimal record builders shared by the protected chain-verification

use crate::coord::{FileLockLease, LeaseMode, LeasePath, RepoPath, Sha256, Text};

pub(super) fn text<const N: usize>(text: &str) -> Text<N> {
    Text::new(text).expect("sample text")
}

pub(super) fn path(path: &str) -> RepoPath {
    RepoPath::new(path).expect("sample path")
}

pub(super) fn sha(label: &str) -> Sha256 {
    Sha256::of(label.as_bytes())
}

pub(super) fn lease(path: LeasePath, mode: LeaseMode) -> FileLockLease {
    FileLockLease { path, mode }
}
