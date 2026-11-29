//! Shared `git` child-process invocation, locale pinning, and plumbing helpers.
//!
//! Keeps locale-neutral `git` process construction (`LC_ALL=C`, no
//! `LANGUAGE`) and test `git` configuration isolation in one place so
//! boundary adapters (`git_border`, CLI `sources`, and tests) invoke `git`
//! uniformly.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::ffi::OsStr;
use std::process::Command;

/// The locale every git Spawn runs gets (`LC_ALL`): git's own, untranslated
/// messages.
const GIT_LOCALE: &str = "C";

/// A command that runs `program` (the git to run) the way Spawn runs every
/// git: in the C locale, `LC_ALL=C` and no `LANGUAGE`.
/// Every git of workspace adapters and of the controller (`spawn-cli`'s
/// `controller_git`) is built here, so none can be left to the host's
/// locale.
///
/// Spawn reads what git answers: a push's summary, a merge's conflict
/// kinds, a listing, an exit code, and the error it quotes in a record or a
/// note. Under a translated locale (`LANG=zh_CN.UTF-8`) git, and the
/// `git-receive-pack` or hook it starts, writes its messages in that
/// language; nothing Spawn decides may change with the host's language.
/// `LC_ALL` wins over `LANG` and every `LC_*`; `LANGUAGE`, which gettext
/// would otherwise read first, is removed. Paths, listings and commit
/// messages are bytes to git in any locale.
pub fn git_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env("LC_ALL", GIT_LOCALE).env_remove("LANGUAGE");
    command
}

/// A command that runs git the way a test runs its own (a seed's `init`,
/// `add` and `commit`, a look at a ref or an index): [`git_command`],
/// without the user's or the system's git configuration.
///
/// `GIT_CONFIG_GLOBAL=/dev/null` and `GIT_CONFIG_NOSYSTEM=1` leave out
/// `~/.gitconfig`, `$XDG_CONFIG_HOME/git/config` and `/etc/gitconfig`, and
/// configuration inherited through the environment (`GIT_CONFIG_COUNT`,
/// `GIT_CONFIG_PARAMETERS`) is removed. So a host whose configuration signs
/// every commit (`commit.gpgsign` with a key no agent holds: `ssh-keygen -Y
/// sign` waits forever), runs hooks (`core.hooksPath`) or refuses to guess
/// an identity (`user.useConfigOnly`) neither hangs nor fails a test, and
/// a configuration a test sets on the command itself still counts. It
/// leaves out every setting, not just signing: no setting of the host's
/// can reach a test's own git. Standard input is empty; the identity
/// (`spawn-test`) is one a test may override with its own `-c`.
///
/// Never Spawn's own git: what Spawn runs must hold under the host's
/// configuration, and a test runs it that way (`spawn-cli`'s
/// `spawns_own_commits_ignore_forced_signing`).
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
