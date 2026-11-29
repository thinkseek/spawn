//! The Bash rules every engine is refused ([`CREDENTIAL_DENY`]).

/// Claude Code permission rules that keep an engine out of the host's
/// credentials and the tools that hold them:
///
/// - Files: the loop's environment (`~/.local/share/spawn-rsi/*.env*`,
///   `env.sh`) and its backups, the fleet's test cluster's files
///   (`fleet-pg`), `~/.config/spawn` (database, R2, backup key, relay and
///   API keys), `~/.config/cloudflare`, `~/.hermes`, `~/.claude` (to
///   Bash all of it; to the Read and Edit tools its sensitive part,
///   [`CLAUDE_DIR_SENSITIVE`](super::claude::CLAUDE_DIR_SENSITIVE)) and `~/.claude.json*`, `~/.ssh`,
///   `~/.gnupg`, the ccd sessions' directories and their test cluster
///   (`/data/tmp/ccd`, `/data/tmp/ccd-pg`).
/// - Programs that read them for whoever runs them: the owner's helpers
///   in `/var/tmp/spawn` (`*.sh`; the fleet's `TMPDIR` is that directory,
///   so not the directory itself), and in every checkout of Spawn
///   `deploy/hold.sh`, `deploy/deploy.sh`, `deploy/test-deploy.sh`,
///   `deploy/cutover-controller.sh` and `deploy/backup` (`lib.sh`, which
///   `pg-backup.sh` and `pg-restore-drill.sh` source).
/// - Killing by name or pattern (`pkill`, `killall`, `kill $(pgrep …)`,
///   `pgrep … | xargs kill`): it reaches other agents' and the gates'
///   processes. So does `kill -1`, which signals every process the user
///   may signal, where `-1` is a whole argument (the patterns never match
///   `-15` or `-19`). `kill <pid>` of the engine's own job stays allowed.
/// - Another process's environment (`/proc/<pid>/environ`, `ps e`): the
///   long-lived spawn processes are also not dumpable
///   (`spawn_host::undumpable`), which is what keeps their environment
///   from the same user.
/// - The accidental prints of a password (url-leak-sources.md): a URL
///   that holds one anywhere in a command (`*://*:*@*`), the whole
///   environment printed (`env`, `printenv`, `export -p`, `declare -x`,
///   `set` and their kin, alone or behind a pipe, `;` or `&&`), process
///   listings with their arguments (`ps -ef`, `ps aux`, `ps -o args`,
///   `pgrep -a`/`-l`, `top -c`, `pstree -a`, `/proc/<pid>/cmdline`), and
///   Claude Code's settings by any path (`cd ~/.claude`). Not `echo $X`,
///   `env -u X` with no command or an interpreter that prints the
///   environment: a glob cannot tell them from what must run, and an
///   engine's environment with no password closes those at the source.
///   The task's prompt says what to do instead (deliver's credentials
///   line): a deny rule carries no message of its own.
///
/// The rest of `~/.claude` is open to the Read, Edit, Grep and Glob tools
/// (issue #78): `memory/`, a project's `memory/` and `workflows/` (workflow
/// transcripts), `plugins/`, `skills/`, `themes/`, `cache/`,
/// `statusline.py` and `CLAUDE.md`. Bash stays closed on every path that
/// names `.claude/`, `/.claude` or `cd .claude`: a glob (`~/.claude/*.json`,
/// `s?ttings.json`), a quote (`se''ttings.json`), an escape or a `cd` then
/// `..` spells any file in it, and a narrower Bash rule cannot tell them
/// apart. Text that names `.claude` with no slash before or after it
/// (`grep -rn "\.claude" crates/`, `git commit -m "fix .claude"`) runs.
///
/// Claude Code's own files under `~/.claude` are its internal writes, not
/// tool calls: a session, its transcript and a resume work with the
/// sensitive part denied (checked, below, with all of it denied).
///
/// Checked with Claude Code 2.1.319 in throwaway interactive sessions
/// started as the Bridge starts engines (bypass mode, these keys inline),
/// on a scratch canary file:
///
/// - Deny rules apply in bypass mode ("bypassPermissions auto-approves
///   every tool call (except explicit deny rules)").
/// - A `Read` rule also stops the Read, Grep and Glob tools and the Bash
///   commands Claude Code reads as reads of the path: cat, head, tail,
///   grep, sed, awk, cp, base64, od and a `<` redirect. It does not stop
///   `source`, `.`, `less`, `xargs cat`, `bash -c` or an interpreter
///   (python3 `open()`).
/// - A `Bash(*<path>*)` rule denies every command whose text names the
///   path, those included.
///
/// So each path has both. What remains open is a command that spells the
/// path without naming it (a variable, a glob, a `cd` then a relative path
/// to an interpreter), a program that reads a file the command does not
/// name, and the environment the engine itself gets. Rules, not a
/// boundary: the boundary would be Claude Code's sandbox, which on Linux
/// needs bubblewrap and socat. The Bash rules also deny ordinary commands
/// that name these files, e.g. `git diff deploy/deploy.sh`; the Read tool
/// still reads the checkout's scripts.
///
/// Keep's delivery folders (`/run/keep`, and `/run/keep-test` for its test
/// deliveries) hold credentials as `~/.config/spawn` does (issue #98), so
/// they are denied the same way, and as there, the files it delivers are
/// denied by name too: a command that spells the folder another way
/// (`cd /run && less keep/typesafe.api-key`, `/run//keep/...`) still names
/// the file. The folder rule names `run/keep`, which the checkout's
/// `scripts/keep/` does not.
pub const CREDENTIAL_DENY: &[&str] = &[
    "Read(~/.local/share/spawn-rsi/*.env*)",
    "Read(~/.local/share/spawn-rsi/env.sh)",
    "Read(~/.local/share/spawn-rsi/backups/**)",
    "Read(~/.local/share/spawn-rsi/fleet-pg/**)",
    "Read(~/.config/spawn/**)",
    "Read(~/.config/cloudflare/**)",
    "Read(~/.hermes/**)",
    "Read(~/.claude/settings*)",
    "Read(~/.claude/.credentials*)",
    "Read(~/.claude/**/*credential*)",
    "Read(~/.claude/.claude.json*)",
    "Read(~/.claude/backups/**)",
    "Read(~/.claude/sessions/**)",
    "Read(~/.claude/session-env/**)",
    "Read(~/.claude/ssh/**)",
    "Read(~/.claude/history.jsonl*)",
    "Read(~/.claude/mcp-needs-auth-cache.json*)",
    "Read(~/.claude/ide/**)",
    "Read(~/.claude/shell-snapshots/**)",
    "Read(~/.claude/debug/**)",
    "Read(~/.claude/file-history/**)",
    "Read(~/.claude/paste-cache/**)",
    "Read(~/.claude/dev-mods/**)",
    "Read(~/.claude/seed-admin/**)",
    "Read(~/.claude/projects/*/*.jsonl*)",
    "Read(~/.claude/projects/*/*/subagents/**)",
    "Read(~/.claude/projects/*/*/tool-results/**)",
    "Read(~/.claude/**/*.key)",
    "Read(~/.claude/**/*.pem)",
    "Read(~/.claude/**/*.env*)",
    "Read(~/.claude.json*)",
    "Read(~/.ssh/**)",
    "Read(~/.gnupg/**)",
    "Read(//run/keep/**)",
    "Read(//run/keep-test/**)",
    "Read(//data/tmp/ccd/**)",
    "Read(//data/tmp/ccd-pg/**)",
    "Read(//var/tmp/spawn/**/*.sh)",
    "Read(~/.pgpass)",
    "Edit(~/.local/share/spawn-rsi/*.env*)",
    "Edit(~/.local/share/spawn-rsi/env.sh)",
    "Edit(~/.local/share/spawn-rsi/backups/**)",
    "Edit(~/.local/share/spawn-rsi/fleet-pg/**)",
    "Edit(~/.config/spawn/**)",
    "Edit(~/.config/cloudflare/**)",
    "Edit(~/.hermes/**)",
    "Edit(~/.claude/settings*)",
    "Edit(~/.claude/.credentials*)",
    "Edit(~/.claude/**/*credential*)",
    "Edit(~/.claude/.claude.json*)",
    "Edit(~/.claude/backups/**)",
    "Edit(~/.claude/sessions/**)",
    "Edit(~/.claude/session-env/**)",
    "Edit(~/.claude/ssh/**)",
    "Edit(~/.claude/history.jsonl*)",
    "Edit(~/.claude/mcp-needs-auth-cache.json*)",
    "Edit(~/.claude/ide/**)",
    "Edit(~/.claude/shell-snapshots/**)",
    "Edit(~/.claude/debug/**)",
    "Edit(~/.claude/file-history/**)",
    "Edit(~/.claude/paste-cache/**)",
    "Edit(~/.claude/dev-mods/**)",
    "Edit(~/.claude/seed-admin/**)",
    "Edit(~/.claude/projects/*/*.jsonl*)",
    "Edit(~/.claude/projects/*/*/subagents/**)",
    "Edit(~/.claude/projects/*/*/tool-results/**)",
    "Edit(~/.claude/**/*.key)",
    "Edit(~/.claude/**/*.pem)",
    "Edit(~/.claude/**/*.env*)",
    "Edit(~/.claude.json*)",
    "Edit(~/.ssh/**)",
    "Edit(~/.gnupg/**)",
    "Edit(//run/keep/**)",
    "Edit(//run/keep-test/**)",
    "Edit(//data/tmp/ccd/**)",
    "Edit(//data/tmp/ccd-pg/**)",
    "Edit(//var/tmp/spawn/**/*.sh)",
    "Edit(~/.pgpass)",
    // The workspaces live under spawn-rsi too, so these name files, not
    // the directory.
    "Bash(*spawn.env*)",
    "Bash(*spawn-rsi/env.sh*)",
    "Bash(*spawn-rsi/backups*)",
    "Bash(*fleet-pg*)",
    "Bash(*.config/spawn*)",
    // Keep's delivery folders, `/run/keep` and `/run/keep-test` both, and
    // the files Keep delivers, by name.
    "Bash(*run/keep*)",
    "Bash(*typesafe.api-key*)",
    "Bash(*ccd-db.url*)",
    "Bash(*ccd-db.pw*)",
    // A passfile by its variable or by its name (113): engines need not
    // name it, since libpq and spawn read it themselves. `echo $PGPASSFILE`
    // is refused too; a search of the code uses Grep, which these miss.
    "Bash(*PGPASSFILE*)",
    "Bash(*.pgpass*)",
    "Bash(*test-database.url*)",
    "Bash(*model-relay.env*)",
    "Bash(*typesafe.env*)",
    "Bash(*backup.key*)",
    "Bash(*r2.env*)",
    "Bash(*.config/cloudflare*)",
    "Bash(*.hermes*)",
    "Bash(*.claude/*)",
    "Bash(*.claude.json*)",
    "Bash(*/.ssh*)",
    "Bash(*.gnupg*)",
    "Bash(*/data/tmp/ccd*)",
    "Bash(*/var/tmp/spawn/*.sh*)",
    "Bash(*livepsql*)",
    "Bash(*pgenv*)",
    "Bash(*/hold.sh*)",
    "Bash(* hold.sh*)",
    "Bash(*/deploy.sh*)",
    "Bash(* deploy.sh*)",
    "Bash(*test-deploy.sh*)",
    "Bash(*cutover-controller*)",
    "Bash(*pg-backup*)",
    "Bash(*pg-restore-drill*)",
    "Bash(*backup/lib.sh*)",
    "Bash(*/environ*)",
    "Bash(*ps *eww*)",
    "Bash(*ps *axe*)",
    "Bash(*ps *auxe*)",
    // A URL that holds a password, anywhere in a command: it shows in
    // other agents' process listings (url-leak-sources.md, 2026-11-06..08).
    "Bash(*://*:*@*)",
    // The whole environment printed: engines' environments hold the test
    // database's URL, and Claude Code hands every tool shell the env block
    // of ~/.claude/settings.json (the gateway key). Alone, or behind a
    // pipe, `;` or `&&`, so the refusal does not depend on Claude Code
    // splitting the command. `printenv HOME`, `set -e`, `export FOO=bar`
    // and `env VAR=x cmd` still run.
    "Bash(env)",
    "Bash(env |*)",
    "Bash(env|*)",
    "Bash(*; env)",
    "Bash(*&& env)",
    "Bash(*; env |*)",
    "Bash(*&& env |*)",
    "Bash(printenv)",
    "Bash(printenv |*)",
    "Bash(printenv|*)",
    "Bash(*; printenv)",
    "Bash(*&& printenv)",
    "Bash(*; printenv |*)",
    "Bash(*&& printenv |*)",
    "Bash(export -p)",
    "Bash(export -p |*)",
    "Bash(export -p|*)",
    "Bash(*; export -p)",
    "Bash(*&& export -p)",
    "Bash(*; export -p |*)",
    "Bash(*&& export -p |*)",
    "Bash(declare -x)",
    "Bash(declare -x |*)",
    "Bash(declare -x|*)",
    "Bash(*; declare -x)",
    "Bash(*&& declare -x)",
    "Bash(*; declare -x |*)",
    "Bash(*&& declare -x |*)",
    "Bash(set)",
    "Bash(set |*)",
    "Bash(set|*)",
    "Bash(*; set)",
    "Bash(*&& set)",
    "Bash(*; set |*)",
    "Bash(*&& set |*)",
    "Bash(export)",
    "Bash(export |*)",
    "Bash(export|*)",
    "Bash(*; export)",
    "Bash(*&& export)",
    "Bash(*; export |*)",
    "Bash(*&& export |*)",
    "Bash(declare)",
    "Bash(declare |*)",
    "Bash(declare|*)",
    "Bash(*; declare)",
    "Bash(*&& declare)",
    "Bash(*; declare |*)",
    "Bash(*&& declare |*)",
    "Bash(declare -p)",
    "Bash(declare -p |*)",
    "Bash(declare -p|*)",
    "Bash(*; declare -p)",
    "Bash(*&& declare -p)",
    "Bash(*; declare -p |*)",
    "Bash(*&& declare -p |*)",
    "Bash(typeset)",
    "Bash(typeset |*)",
    "Bash(typeset|*)",
    "Bash(*; typeset)",
    "Bash(*&& typeset)",
    "Bash(*; typeset |*)",
    "Bash(*&& typeset |*)",
    "Bash(typeset -p)",
    "Bash(typeset -p |*)",
    "Bash(typeset -p|*)",
    "Bash(*; typeset -p)",
    "Bash(*&& typeset -p)",
    "Bash(*; typeset -p |*)",
    "Bash(*&& typeset -p |*)",
    "Bash(typeset -x)",
    "Bash(typeset -x |*)",
    "Bash(typeset -x|*)",
    "Bash(*; typeset -x)",
    "Bash(*&& typeset -x)",
    "Bash(*; typeset -x |*)",
    "Bash(*&& typeset -x |*)",
    "Bash(env -0)",
    "Bash(env -0 |*)",
    "Bash(env -0|*)",
    "Bash(*; env -0)",
    "Bash(*&& env -0)",
    "Bash(*; env -0 |*)",
    "Bash(*&& env -0 |*)",
    "Bash(env --null)",
    "Bash(env --null |*)",
    "Bash(env --null|*)",
    "Bash(*; env --null)",
    "Bash(*&& env --null)",
    "Bash(*; env --null |*)",
    "Bash(*&& env --null |*)",
    "Bash(/usr/bin/env)",
    "Bash(/usr/bin/env |*)",
    "Bash(/usr/bin/env|*)",
    "Bash(*; /usr/bin/env)",
    "Bash(*&& /usr/bin/env)",
    "Bash(*; /usr/bin/env |*)",
    "Bash(*&& /usr/bin/env |*)",
    "Bash(command env)",
    "Bash(command env |*)",
    "Bash(command env|*)",
    "Bash(*; command env)",
    "Bash(*&& command env)",
    "Bash(*; command env |*)",
    "Bash(*&& command env |*)",
    // Process listings with their arguments: a URL on another agent's
    // command line shows in them. `ps -p <pid>`, `pgrep -f` (pids only),
    // `top -b -n 1` and `pstree -p` still run.
    "Bash(*ps -ef*)",
    "Bash(*ps -fe*)",
    "Bash(*ps -eF*)",
    "Bash(*ps -f *)",
    "Bash(*ps -fp*)",
    "Bash(*ps aux*)",
    "Bash(*ps axu*)",
    "Bash(*ps -aux*)",
    "Bash(*ps *args*)",
    "Bash(*ps *cmd*)",
    "Bash(*ps *command*)",
    "Bash(*pgrep* -a*)",
    "Bash(*pgrep* -fa*)",
    "Bash(*pgrep* -af*)",
    "Bash(*pgrep* -l*)",
    "Bash(*pgrep* -fl*)",
    "Bash(*pgrep* -lf*)",
    "Bash(*pgrep* --list*)",
    "Bash(*ps ax*)",
    // `ps x` and `top … -c` at a command position only (113, rev-e's N3
    // on 108): anywhere, they refused `ls groups x`, `jq '.ps x'` and
    // `systemctl --user stop x; sh -c true`. Not after `||` or a newline
    // (Claude Code checks each part of a compound command), `(` or a
    // backtick (open).
    "Bash(ps x*)",
    "Bash(*; ps x*)",
    "Bash(*&& ps x*)",
    "Bash(*| ps x*)",
    "Bash(*$(ps x*)",
    "Bash(*ps -e -f*)",
    "Bash(*ps -A -f*)",
    "Bash(*ps -Af*)",
    "Bash(*ps -wwf*)",
    "Bash(*ps -wf*)",
    "Bash(top *-c*)",
    "Bash(*; top *-c*)",
    "Bash(*&& top *-c*)",
    "Bash(*| top *-c*)",
    "Bash(*$(top *-c*)",
    "Bash(*pstree -a*)",
    "Bash(*pstree -pa*)",
    "Bash(*pstree -ap*)",
    "Bash(*pstree * -a*)",
    "Bash(*/cmdline*)",
    "Read(//proc/**)",
    // Claude Code's settings by any path (they hold the gateway key):
    // `cd ~/.claude && grep … settings.json` names no file the rules above
    // know. A workspace's own .claude is refused too. Bash stays closed on
    // all of `.claude` (issue #78's review): a glob, a quote or an escape
    // spells any file in it, so only the Read and Edit rules are narrow.
    "Bash(*/.claude*)",
    "Bash(*cd .claude*)",
    "Bash(*settings.local.json*)",
    // Killing by name or pattern reaches other agents' and gates'
    // processes (2026-11-08 05:19: a resident's `pkill -f 'cargo test'`
    // killed a ccd's run). `kill <pid>` stays: an engine stops its own
    // background jobs by their id.
    "Bash(pkill:*)",
    "Bash(killall:*)",
    "Bash(*pkill *)",
    "Bash(*killall *)",
    "Bash(*kill *$(pgrep*)",
    "Bash(*kill *`pgrep*)",
    "Bash(*kill *$(pidof*)",
    "Bash(*pgrep *|*kill*)",
    "Bash(*pidof *|*kill*)",
    // A signal to every process the user may signal: `-1` as a whole
    // argument, never as the first digits of `-15` or `-19`. Not
    // `Bash(kill -1:*)`: a prefix match, it also catches `kill -15`.
    "Bash(*kill -1)",
    "Bash(*kill -1 *)",
    "Bash(*kill -- -1)",
    "Bash(*kill -- -1 *)",
    "Bash(*kill * -1)",
    "Bash(*kill * -1 *)",
    // A pipeline that ends in `xargs kill` (ps | grep | awk | xargs kill):
    // the id it kills is the pipeline's to choose.
    "Bash(*xargs kill*)",
    "Bash(*xargs * kill*)",
];
