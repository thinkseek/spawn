//! The lines every worker prompt carries inline, contracted or not (the
//! engines' deny rules carry no message of their own, so the prompt says
//! what to do instead), and [`one_line`], which every digest line and stub
//! cuts text with. A leaf: [`super::prompts`] and [`super::stub`] both read
//! it.

/// The line every task's prompt carries about databases and credentials.
/// The Bridge sets `SPAWN_TEST_DATABASE_URL` to the fleet's own test server
/// (`SPAWN_FLEET_TEST_DATABASE_URL`); without one a worker went looking for
/// a database in the loop's environment file (2026-11-08). Its second
/// sentence says what to do instead of what the engines' settings refuse
/// (`CREDENTIAL_DENY`): a deny rule carries no message of its own.
pub(crate) const CREDENTIALS_LINE: &str = "Your test database is $SPAWN_TEST_DATABASE_URL; never \
read any credential file, never put a URL on a command line, never print or echo it. A command \
that prints the whole environment, lists processes with their arguments, reads a credential file \
or holds a URL with its password is refused: the variable is already in your environment; name it \
($SPAWN_TEST_DATABASE_URL), never expand or print it; find a process with `pgrep -f` (pids only) \
or `ps -p <pid>`, in a command of its own.";

/// The line every task's prompt carries about other processes: a resident
/// killed a ccd's test run with `pkill -f 'cargo test'` (2026-11-08); the
/// engines' settings deny killing by pattern too (`CREDENTIAL_DENY`).
pub(crate) const PROCESSES_LINE: &str =
    "Never kill a process you did not start; stop your own background jobs by their id.";

/// `text` on one line, cut to `limit` characters.
pub(crate) fn one_line(text: &str, limit: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        flat
    } else {
        format!("{}…", flat.chars().take(limit).collect::<String>())
    }
}
