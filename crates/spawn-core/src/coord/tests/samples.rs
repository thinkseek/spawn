#![cfg(test)]

//! Minimal record builders shared by the protected chain-verification
//! contract ([`super::chain`]): bounded text, repo paths, digests and leases.

use crate::coord::{FileLockLease, LeaseMode, LeasePath, RepoPath, Sha256, Text};

pub(super) fn text<const N: usize>(text: &str) -> Text<N> {
    Text::new(text).expect("sample text")
}

pub(super) fn path(path: &str) -> RepoPath {
    RepoPath::new(path).expect("sample path")
}

/// A digest named by a label: the SHA-256 of the label's bytes.
pub(super) fn sha(label: &str) -> Sha256 {
    Sha256::of(label.as_bytes())
}

pub(super) fn lease(path: LeasePath, mode: LeaseMode) -> FileLockLease {
    FileLockLease { path, mode }
}
