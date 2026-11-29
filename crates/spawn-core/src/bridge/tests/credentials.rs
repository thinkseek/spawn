#![cfg(test)]

/// Claude Code's documented Bash rule: `*` matches any text.
fn glob(pattern: &str, text: &str) -> bool {
    let (pattern, text): (Vec<char>, Vec<char>) =
        (pattern.chars().collect(), text.chars().collect());
    let mut reach = vec![vec![false; text.len() + 1]; pattern.len() + 1];
    reach[0][0] = true;
    for i in 1..=pattern.len() {
        for j in 0..=text.len() {
            reach[i][j] = if pattern[i - 1] == '*' {
                reach[i - 1][j] || (j > 0 && reach[i][j - 1])
            } else {
                j > 0 && reach[i - 1][j - 1] && pattern[i - 1] == text[j - 1]
            };
        }
    }
    reach[pattern.len()][text.len()]
}

#[test]
fn engines_are_refused_the_accidental_prints_of_a_password() {
    let refused = |command: &str| {
        super::CREDENTIAL_DENY.iter().any(|rule| {
            rule.strip_prefix("Bash(")
                .and_then(|body| body.strip_suffix(')'))
                .is_some_and(|body| glob(body, command))
        })
    };
    let parts = |command: &str| {
        command
            .split(['|', ';', '&', '\n'])
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    for command in [
        "env",
        "env | grep -i spawn",
        "env|grep PG",
        "cd /tmp && env",
        "cd /tmp; env | sort",
        "printenv | grep DATABASE",
        "export -p",
        "declare -x",
        "set | grep SPAWN",
        "typeset -p",
        "env --null | tr '\\0' '\\n'",
        "/usr/bin/env",
        "command env",
        "cat /proc/self/environ",
        "psql 'postgres://bb:made-up-pw@localhost/bb' -c 'select 1'",
        "cd /tmp; SPAWN_TEST_DATABASE_URL=postgres://bb:pw@localhost/bb cargo test",
        "ps -ef | grep cargo",
        "ps aux",
        "ps -eo pid,args",
        "ps -o cmd= -p 1",
        "pgrep -af cargo",
        "pgrep -u 501 -a sh",
        "cat /proc/1/cmdline",
        "top -b -n 1 -c",
        "pstree -ap",
        "cd ~/.claude && grep TOKEN settings.json",
        "cd; cd .claude; less settings.json",
        "python3 -c \"open('/home/bb/.claude/settings.local.json')\"",
        "strings ~/.local/share/spawn-rsi/spawn.env.bak-relay",
        "cat $PGPASSFILE",
        "cat ~/.pgpass",
        "ps x",
        "cd /tmp && ps x",
        "uptime; ps x",
        "echo $(ps xww)",
        "pgrep -f cargo | ps x",
        "uptime && top -b -n 1 -c",
        "echo $(top -b -n 1 -c)",
    ] {
        assert!(refused(command), "{command}");
    }
    for command in [
        "env VAR=x cargo test",
        "env -u FOO sh -c true",
        "env -i PATH=/usr/bin sh -c true",
        "printenv HOME",
        "set -euo pipefail; make",
        "export FOO=bar",
        "declare -a list",
        "declare -p FOO",
        "psql 'postgres://bb@localhost/bb' -c 'select 1'",
        "curl -s http://127.0.0.1:8787/api/rsi",
        "ps -p 123",
        "ps -o pid,etime -p 123",
        "pgrep -f cargo",
        "pgrep -x tmux",
        "kill 123",
        "cat /proc/loadavg",
        "ls ~/.config",
        "top -b -n 1",
        "pstree -p",
        "cd env && ls",
        "ls groups x",
        "cargo test -- steps x",
        "jq '.ps x' report.json",
        "systemctl --user stop x; sh -c true",
    ] {
        assert!(!refused(command), "{command}");
        for part in parts(command) {
            assert!(!refused(&part), "{command}: {part}");
        }
    }
    assert!(super::CREDENTIAL_DENY.contains(&"Read(//proc/**)"));
}

/// Claude Code's Read and Edit rules (gitignore style): `**/` is any
/// number of directories, a trailing `**` anything, `*` anything but a
/// `/`.
fn path_glob(pattern: &str, path: &str) -> bool {
    if let Some(rest) = pattern.strip_prefix("**/") {
        return path_glob(rest, path)
            || path
                .match_indices('/')
                .any(|(at, _)| path_glob(rest, &path[at + 1..]));
    }
    if pattern == "**" {
        return true;
    }
    match pattern.chars().next() {
        None => path.is_empty(),
        Some('*') => {
            let rest = &pattern[1..];
            path_glob(rest, path)
                || path
                    .char_indices()
                    .take_while(|(_, c)| *c != '/')
                    .any(|(at, c)| path_glob(rest, &path[at + c.len_utf8()..]))
        }
        Some(c) => path
            .strip_prefix(c)
            .is_some_and(|tail| path_glob(&pattern[c.len_utf8()..], tail)),
    }
}

fn denied_by(tool: &str, path: &str) -> bool {
    super::CREDENTIAL_DENY.iter().any(|rule| {
        rule.strip_prefix(tool)
            .and_then(|body| body.strip_prefix('('))
            .and_then(|body| body.strip_suffix(')'))
            .is_some_and(|pattern| path_glob(pattern, path))
    })
}

fn bash_refused(command: &str) -> bool {
    super::CREDENTIAL_DENY.iter().any(|rule| {
        rule.strip_prefix("Bash(")
            .and_then(|body| body.strip_suffix(')'))
            .is_some_and(|body| glob(body, command))
    })
}

#[test]
fn the_path_glob_reads_rules_as_claude_code_does() {
    assert!(path_glob("~/.claude/**/*.pem", "~/.claude/a.pem"));
    assert!(path_glob("~/.claude/**/*.pem", "~/.claude/x/y/a.pem"));
    assert!(!path_glob("~/.claude/*.pem", "~/.claude/x/a.pem"));
    assert!(path_glob(
        "~/.claude/sessions/**",
        "~/.claude/sessions/1.json"
    ));
    assert!(!path_glob(
        "~/.claude/settings*",
        "~/.claude/projects/settings.json"
    ));
}

/// Issue #98: Keep's delivery folders are denied to the Read and Edit
/// tools and to every Bash command that names them; the checkout's
/// `scripts/keep/` and a mere `keep` still run.
#[test]
fn engines_are_denied_keep_s_delivery_folders() {
    for path in [
        "//run/keep/typesafe.api-key",
        "//run/keep/a/b",
        "//run/keep-test/VERSION",
    ] {
        assert!(denied_by("Read", path), "Read {path}");
        assert!(denied_by("Edit", path), "Edit {path}");
    }
    for path in ["//run/keeper/x", "//run/user/1000/keep"] {
        assert!(!denied_by("Read", path), "Read {path}");
    }
    for command in [
        "cat /run/keep/typesafe.api-key",
        "ls -la /run/keep",
        "ls /run/keep-test/",
        "cat /run/keep-test/VERSION",
        "python3 -c \"open('/run/keep/typesafe.api-key')\"",
        "cd /run && less keep/typesafe.api-key",
        "less /run//keep/typesafe.api-key",
        "cd /run/./keep && cat ccd-db.url",
        "cd / && cat run//keep/ccd-db.pw",
    ] {
        assert!(bash_refused(command), "{command}");
    }
    for rule in [
        "Bash(*typesafe.api-key*)",
        "Bash(*ccd-db.url*)",
        "Bash(*ccd-db.pw*)",
    ] {
        assert!(super::CREDENTIAL_DENY.contains(&rule), "{rule}");
    }
    for command in [
        "bash scripts/keep/credential-health.sh",
        "bash scripts/keep/test-credential-health.sh",
        "ls scripts/keep",
        "git log -- scripts/keep/",
        "cargo test -p spawn-core keep",
        "cargo test -p spawn-core --lib -- engines_are_denied_keep_s_delivery_folders",
        "systemctl --user status spawn-jev-relay",
        "bash rsi/scenarios/nightly/201.sh",
    ] {
        assert!(!bash_refused(command), "{command}");
    }
}

/// Issue #78: Claude Code's sensitive files under `~/.claude` stay
/// denied to the Read and Edit tools; its memory, a project's memory
/// and workflow transcripts, plugins, skills, themes, cache, status
/// line and `CLAUDE.md` are theirs to use. Bash is refused all of
/// `~/.claude`, either way.
#[test]
fn engines_keep_claude_code_s_secrets_and_get_its_working_files() {
    let sensitive = [
        "~/.claude/settings.json",
        "~/.claude/settings.local.json",
        "~/.claude/settings.json.bak",
        "~/.claude/settings.json.bak-2026-11-01",
        "~/.claude/.credentials.json",
        "~/.claude/.claude.json",
        "~/.claude/backups/settings.json.1",
        "~/.claude/backups/a/b/.credentials.json",
        "~/.claude/sessions/1234.json",
        "~/.claude/session-env/c",
        "~/.claude/ssh/id_ed25519",
        "~/.claude/history.jsonl",
        "~/.claude/mcp-needs-auth-cache.json",
        "~/.claude/ide/41234.lock",
        "~/.claude/shell-snapshots/snapshot-bash-1.sh",
        "~/.claude/debug/abc.txt",
        "~/.claude/file-history/a",
        "~/.claude/paste-cache/b",
        "~/.claude/dev-mods/m.js",
        "~/.claude/seed-admin/seed.json",
        "~/.claude/projects/-proj/abc.jsonl",
        "~/.claude/projects/-proj/abc.jsonl.rebuilt-pending",
        "~/.claude/projects/-proj/abc/subagents/x.jsonl",
        "~/.claude/projects/-proj/abc/tool-results/x",
        "~/.claude/gateway.key",
        "~/.claude/plugins/x/server.pem",
        "~/.claude/projects/p/.env",
        "~/.claude/projects/p/prod.env.local",
        "~/.claude/plugins/x/credentials.toml",
        "~/.claude.json",
        "~/.claude.json.backup",
    ];
    for path in sensitive {
        assert!(denied_by("Read", path), "Read {path}");
        assert!(denied_by("Edit", path), "Edit {path}");
    }
    let working = [
        "~/.claude/memory/MEMORY.md",
        "~/.claude/memory/notes/a.md",
        "~/.claude/projects/-proj/memory/MEMORY.md",
        "~/.claude/projects/-proj/workflows/w.jsonl",
        "~/.claude/plugins/p/index.js",
        "~/.claude/plugins/marketplace/plugin.json",
        "~/.claude/skills/review/SKILL.md",
        "~/.claude/themes/dark.json",
        "~/.claude/cache/changelog.md",
        "~/.claude/statusline.py",
        "~/.claude/CLAUDE.md",
    ];
    for path in working {
        assert!(!denied_by("Read", path), "Read {path}");
        assert!(!denied_by("Edit", path), "Edit {path}");
    }
    for path in sensitive.iter().chain(&working) {
        for command in [
            format!("cat {path}"),
            format!("python3 -c \"open('{}')\"", path.replace('~', "/home/bb")),
            format!("less \"$HOME/{}\"", &path[2..]),
        ] {
            assert!(bash_refused(&command), "{command}");
        }
    }
}

/// Issue #78's review (F1, F2): Bash stays closed on `~/.claude`,
/// since a glob, a quote, an escape or a `cd` then `..` reaches any
/// file in it; text that names `.claude` with no slash runs.
#[test]
fn engines_cannot_spell_their_way_to_claude_code_s_secrets() {
    for command in [
        "cd ~/.claude && grep TOKEN settings.json",
        "cd; cd .claude; less settings.json",
        "cd .claude && cat settings.json",
        "cd \"$HOME/.claude\" && cat settings.json",
        "cd $HOME/.claude; cat settings.json",
        "pushd ~/.claude >/dev/null; cat settings.json",
        "ls ~/.claude",
        "grep -r TOKEN ~/.claude/",
        "grep -r TOKEN ~/.claude*",
        "find ~/.claude -name 'settings*'",
        "cat ~/.claude/*.json",
        "cat ~/.claude/s*",
        "cat ~/.claude/set?ings.json",
        "cat ~/.claude/se''ttings.json",
        "cat ~/.claude/s\\ettings.json",
        "tar czf /tmp/x.tgz ~/.claude/*",
        "cat ~/.claude/./settings.json",
        "cat ~/.claude/memory/../settings.json",
        "cd ~/.claude/memory && cat ../settings.json",
        "cat ~/.claude//settings.json",
        "cat ~/.claude/{settings,x}.json",
        "cat \"$HOME/.claude/\"settings.json",
        "python3 -c \"open('/home/bb/.claude/settings.local.json')\"",
        "python3 -c \"open('/home/bb/.claude/settings.json')\"",
        "python3 -c \"import os; os.chdir('/home/bb/.claude'); print(open('settings.json').read())\"",
        "cat ~/.claude.json",
        "cat .claude/settings.json",
    ] {
        assert!(bash_refused(command), "{command}");
    }
    for command in [
        "grep -rn \"\\.claude\" crates/",
        "git commit -m \"fix .claude\"",
        "cargo test -p spawn-core | jq .key",
        "cd .. && ls",
    ] {
        assert!(!bash_refused(command), "{command}");
    }
}

/// One list of what is sensitive under a Claude Code directory, read in
/// two places: the `~/.claude` Read and Edit rules of
/// [`super::CREDENTIAL_DENY`] are exactly [`super::claude_dir_rules`]
/// of `~/.claude`, both ways.
#[test]
fn the_claude_directory_rules_are_the_credential_rules_for_claude_s_own() {
    let listed: std::collections::BTreeSet<String> = super::CREDENTIAL_DENY
        .iter()
        .filter(|rule| rule.starts_with("Read(~/.claude/") || rule.starts_with("Edit(~/.claude/"))
        .map(|rule| (*rule).to_string())
        .collect();
    let generated: std::collections::BTreeSet<String> =
        super::claude_dir_rules("~/.claude").into_iter().collect();
    assert_eq!(listed, generated);
    assert_eq!(generated.len(), 2 * super::CLAUDE_DIR_SENSITIVE.len());
}

/// Issue #79's review (F4): a Claude Code directory of the engine's own
/// is denied its secrets to Read and Edit, `.claude.json` included, and
/// every Bash command that names it.
#[test]
fn an_engines_own_claude_directory_is_closed_to_bash() {
    let rules = super::claude_dir_deny("/home/bb/.claude-fleet/");
    let denied = |tool: &str, path: &str| {
        rules.iter().any(|rule| {
            rule.strip_prefix(tool)
                .and_then(|body| body.strip_prefix('('))
                .and_then(|body| body.strip_suffix(')'))
                .is_some_and(|pattern| path_glob(pattern, path))
        })
    };
    let refused = |command: &str| {
        rules.iter().any(|rule| {
            rule.strip_prefix("Bash(")
                .and_then(|body| body.strip_suffix(')'))
                .is_some_and(|body| glob(body, command))
        })
    };
    for path in [
        "//home/bb/.claude-fleet/settings.json",
        "//home/bb/.claude-fleet/.claude.json",
        "//home/bb/.claude-fleet/.credentials.json",
        "//home/bb/.claude-fleet/projects/-proj/abc.jsonl",
        "//home/bb/.claude-fleet/projects/-proj/abc.jsonl.rebuilt-pending",
    ] {
        assert!(denied("Read", path), "Read {path}");
        assert!(denied("Edit", path), "Edit {path}");
    }
    for path in [
        "//home/bb/.claude-fleet/memory/MEMORY.md",
        "//home/bb/.claude-fleet/projects/-proj/workflows/w.jsonl",
    ] {
        assert!(!denied("Read", path), "Read {path}");
    }
    for command in [
        "cat /home/bb/.claude-fleet/*.json",
        "cat ~/.claude-fleet/settings.json",
        "cat $HOME/.claude-fleet/settings.json",
        "cat /home/bb//.claude-fleet/settings.json",
        "cd ~ && cd .claude-fleet && cat settings.json",
        "cat .claude-fleet/settings.json",
        "cat $CLAUDE_CONFIG_DIR/settings.json",
    ] {
        assert!(refused(command), "{command}");
    }
    assert!(!refused("cargo test -p spawn-core"));
    assert!(super::claude_dir_deny("").is_empty());
    assert!(super::claude_dir_deny("/").is_empty());
    // A relative directory gets no Read or Edit rule: `spawn loop`
    // refuses one before any engine starts.
    assert!(
        super::claude_dir_deny("fleet-claude")
            .iter()
            .all(|rule| rule.starts_with("Bash("))
    );
}
