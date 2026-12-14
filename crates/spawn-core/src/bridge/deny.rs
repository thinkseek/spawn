//! The Bash rules every engine is refused ([`CREDENTIAL_DENY`]).

macro_rules! deny_rules {
    (
        read_edit: [$($re:literal),* $(,)?],
        bash_mid: [$($mid:literal),* $(,)?],
        env_cmds: [$($cmd:literal),* $(,)?],
        bash_ps: [$($ps:literal),* $(,)?],
        shell_5_a: [$($s5a:literal),* $(,)?],
        bash_ps2: [$($ps2:literal),* $(,)?],
        shell_5_b: [$($s5b:literal),* $(,)?],
        tail: [$($tail:literal),* $(,)?],
    ) => {
        &[
            $(concat!("Read(", $re, ")"),)*
            $(concat!("Edit(", $re, ")"),)*
            $(concat!("Bash(", $mid, ")"),)*
            $(
                concat!("Bash(", $cmd, ")"),
                concat!("Bash(", $cmd, " |*)"),
                concat!("Bash(", $cmd, "|*)"),
                concat!("Bash(*; ", $cmd, ")"),
                concat!("Bash(*&& ", $cmd, ")"),
                concat!("Bash(*; ", $cmd, " |*)"),
                concat!("Bash(*&& ", $cmd, " |*)"),
            )*
            $(concat!("Bash(", $ps, ")"),)*
            $(
                concat!("Bash(", $s5a, ")"),
                concat!("Bash(*; ", $s5a, ")"),
                concat!("Bash(*&& ", $s5a, ")"),
                concat!("Bash(*| ", $s5a, ")"),
                concat!("Bash(*$(", $s5a, ")"),
            )*
            $(concat!("Bash(", $ps2, ")"),)*
            $(
                concat!("Bash(", $s5b, ")"),
                concat!("Bash(*; ", $s5b, ")"),
                concat!("Bash(*&& ", $s5b, ")"),
                concat!("Bash(*| ", $s5b, ")"),
                concat!("Bash(*$(", $s5b, ")"),
            )*
            $($tail,)*
        ]
    };
}

/// Claude Code permission rules that keep an engine out of the host's
pub const CREDENTIAL_DENY: &[&str] = deny_rules! {
    read_edit: [
        "~/.local/share/spawn-rsi/*.env*", "~/.local/share/spawn-rsi/env.sh",
        "~/.local/share/spawn-rsi/backups/**", "~/.local/share/spawn-rsi/fleet-pg/**",
        "~/.config/spawn/**", "~/.config/cloudflare/**", "~/.hermes/**",
        "~/.claude/settings*", "~/.claude/.credentials*", "~/.claude/**/*credential*",
        "~/.claude/.claude.json*", "~/.claude/backups/**", "~/.claude/sessions/**",
        "~/.claude/session-env/**", "~/.claude/ssh/**", "~/.claude/history.jsonl*",
        "~/.claude/mcp-needs-auth-cache.json*", "~/.claude/ide/**",
        "~/.claude/shell-snapshots/**", "~/.claude/debug/**", "~/.claude/file-history/**",
        "~/.claude/paste-cache/**", "~/.claude/dev-mods/**", "~/.claude/seed-admin/**",
        "~/.claude/projects/*/*.jsonl*", "~/.claude/projects/*/*/subagents/**",
        "~/.claude/projects/*/*/tool-results/**", "~/.claude/**/*.key",
        "~/.claude/**/*.pem", "~/.claude/**/*.env*", "~/.claude.json*",
        "~/.ssh/**", "~/.gnupg/**", "//run/keep/**", "//run/keep-test/**",
        "//data/tmp/ccd/**", "//data/tmp/ccd-pg/**", "//var/tmp/spawn/**/*.sh", "~/.pgpass",
    ],
    bash_mid: [
        "*spawn.env*", "*spawn-rsi/env.sh*", "*spawn-rsi/backups*", "*fleet-pg*",
        "*.config/spawn*", "*run/keep*", "*typesafe.api-key*", "*ccd-db.url*", "*ccd-db.pw*",
        "*PGPASSFILE*", "*.pgpass*", "*test-database.url*", "*model-relay.env*",
        "*typesafe.env*", "*backup.key*", "*r2.env*", "*.config/cloudflare*", "*.hermes*",
        "*.claude/*", "*.claude.json*", "*/.ssh*", "*.gnupg*", "*/data/tmp/ccd*",
        "*/var/tmp/spawn/*.sh*", "*livepsql*", "*pgenv*", "*/hold.sh*", "* hold.sh*",
        "*/deploy.sh*", "* deploy.sh*", "*test-deploy.sh*", "*cutover-controller*",
        "*pg-backup*", "*pg-restore-drill*", "*backup/lib.sh*", "*/environ*",
        "*ps *eww*", "*ps *axe*", "*ps *auxe*", "*://*:*@*",
    ],
    env_cmds: [
        "env", "printenv", "export -p", "declare -x", "set", "export", "declare",
        "declare -p", "typeset", "typeset -p", "typeset -x", "env -0", "env --null",
        "/usr/bin/env", "command env",
    ],
    bash_ps: [
        "*ps -ef*", "*ps -fe*", "*ps -eF*", "*ps -f *", "*ps -fp*", "*ps aux*",
        "*ps axu*", "*ps -aux*", "*ps *args*", "*ps *cmd*", "*ps *command*",
        "*pgrep* -a*", "*pgrep* -fa*", "*pgrep* -af*", "*pgrep* -l*", "*pgrep* -fl*",
        "*pgrep* -lf*", "*pgrep* --list*", "*ps ax*",
    ],
    shell_5_a: ["ps x*"],
    bash_ps2: ["*ps -e -f*", "*ps -A -f*", "*ps -Af*", "*ps -wwf*", "*ps -wf*"],
    shell_5_b: ["top *-c*"],
    tail: [
        "Bash(*pstree -a*)", "Bash(*pstree -pa*)", "Bash(*pstree -ap*)", "Bash(*pstree * -a*)",
        "Bash(*/cmdline*)", "Read(//proc/**)", "Bash(*/.claude*)", "Bash(*cd .claude*)",
        "Bash(*settings.local.json*)", "Bash(pkill:*)", "Bash(killall:*)", "Bash(*pkill *)",
        "Bash(*killall *)", "Bash(*kill *$(pgrep*)", "Bash(*kill *`pgrep*)",
        "Bash(*kill *$(pidof*)", "Bash(*pgrep *|*kill*)", "Bash(*pidof *|*kill*)",
        "Bash(*kill -1)", "Bash(*kill -1 *)", "Bash(*kill -- -1)", "Bash(*kill -- -1 *)",
        "Bash(*kill * -1)", "Bash(*kill * -1 *)", "Bash(*xargs kill*)", "Bash(*xargs * kill*)",
    ],
};
