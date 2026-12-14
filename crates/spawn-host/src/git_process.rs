//! Shared locale-pinned `git` child-process builders.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::ffi::OsStr;
use std::process::Command;

/// Construct a `git` [`Command`] pinned to `LC_ALL=C` with `LANGUAGE` removed.
pub fn git_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env("LC_ALL", "C").env_remove("LANGUAGE");
    command
}

/// Construct a test-isolated `git` [`Command`] ignoring host/global/env git configs.
#[cfg(any(test, feature = "testing"))]
pub fn test_git_command() -> Command {
    let mut command = git_command("git");
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .stdin(std::process::Stdio::null())
        .args([
            "-c",
            "user.name=spawn-test",
            "-c",
            "user.email=spawn@localhost",
        ]);
    command
}
