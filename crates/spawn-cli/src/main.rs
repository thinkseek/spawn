//! The `spawn` binary: subcommand dispatch and help index.

#![forbid(unsafe_code)]

mod ack;
mod admission;
mod agent_cmd;
mod agent_jobs;
mod alerts;
mod auth;
mod automations;
mod automations_cli;
mod backup;
mod commands;
mod commit_map;
mod commit_now;
mod config;
mod config_file;
mod context;
mod coord_cli;
mod coord_store;
mod coord_view;
mod core_lines_sample;
mod cost;
mod deliver;
mod disk;
mod dispatch;
mod drift;
mod feature_inventory;
mod feature_landings;
mod feature_observe;
mod feature_sync;
mod feature_verify;
mod follow_up_cli;
mod follow_up_files;
mod friction_analyst;
mod gate;
mod gc;
mod grading;
mod integrate;
mod judge_watch;
mod main_merge;
mod managed_sources;
mod mask;
mod memory;
mod missions;
mod model_prices;
mod nodes;
mod objectives;
mod provenance;
mod push;
mod recover;
mod remote_agent;
mod remote_main_sync;
mod remote_redispatch;
mod resolve;
mod rewrite_guard;
mod runtime;
mod scorecard;
mod scratch_owner;
mod scratch_sweep;
mod serve;
mod set_aside;
mod sources;
mod storage;
mod storage_bytes;
mod supervise;
mod text_util;
mod toml_parser;
mod verify;

pub(crate) use config::{Flags, env_or, env_value, open_store};

use commands::{engine, inspect, loops, queue};

const USAGE: &str = "usage: spawn <init-db|submit|tick|loop|mission|task|resident|integrate|serve|fleet|tail|run|version>";

const MORE_USAGE: &str = concat!(
    "       spawn scorecard [--mission N] [--since <time>] [--until <time>] [--json] [--root <dir>]\n       \
     spawn node list [--json]\n       \
     spawn node drain|undrain|remove <name>\n       \
     spawn node enroll-token <name> [--cell <cell>] [--primary-pubkey <base64url> | --primary-pubkey-file <path>]\n       \
     spawn node revoke <name>\n       \
     spawn node release <tag> [--dir <path>] [--build-sha <sha>]\n       \
     spawn node release off\n       \
     spawn remote-agent enqueue --engine <engine> --base-commit <40-hex> [--workspace-repo <repo>] [--attendance unattended|attended] [--target-node <name-or-id>] [--model <model>] [--prompt <text>] [--json]\n       \
     spawn remote-agent status [--job-id <id>] [--json]\n       \
     spawn remote-agent recover --job-id <id> [--target-node <name-or-id>] [--checkpoint-turn <n>] [--target-engine <eng>] [--target-model <model>] [--cas-dir <dir>] [--json]\n       \
     spawn remote-agent checkpoint <capture|verify|drill> ...\n       \
     spawn alerts --once [--json] [--since <90s|30m|2h|1d|ms>]\n       \
     spawn alerts --follow [--json] [--since <event id>]\n       \
     spawn alert judge <key> [<key>...] right|false|stale|duplicate\n       \
     spawn alert record < <one alert.fired or alert.cleared JSON object>\n       \
     spawn backup dump|bundle|verify [--root <dir>]\n       \
     spawn backup restore-drill [--root <dir>] [--into <dir>] [--keep] [--only missions|controllers|transcripts|sync]\n       \
     spawn backup cas snapshot|restore|verify|key-of [...]\n       \
     spawn store put --area transcripts|sessions [--from <dir>] [--root <dir>]\n       \
     spawn store plan --area <area> [--from <dir>] [--root <dir>] [--list <file>]\n       \
     spawn store get --area <area> --path <file> --into <dir> [--root <dir>]\n       \
     spawn store list|verify --area <area> [--root <dir>]\n       \
     spawn storage reconcile [--root <dir>] [--cas-dir <dir>] [--reason <prefix>] [--json]\n       \
     spawn storage gc [--root <dir>] [--cas-dir <dir>] [--grace-secs <secs>] [--json]\n       \
     spawn storage verify-bundle --bundle <output-path> [--project <name>] [--repo <bare repo>] [--root <dir>] [--cas-dir <dir>] [--json]\n       \
     spawn storage disks [--json]\n       \
     spawn ack <command id> done|declined [<why>]\n       \
     spawn mask --values <file>\n       \
     spawn mask-hook --values <file>\n       \
     spawn verify <mission>/<objective> --by <name> --how <text> --result pass|fail\n       \
     spawn verify list\n       \
     spawn decide --about mission:N|task:N|fleet (--text <text|-> | --text-file <path>) [--supersedes <digest>] [--cas-dir <dir>]\n       \
     spawn context show <digest> [--cas-dir <dir>]\n       \
     spawn context export-chain --tasks <id1[,id2,...]> [--cas-dir <dir>]\n       \
     spawn context verify-chain --trust-anchors <file> <file|->\n       \
     spawn context plan-waves <file|->\n       \
     spawn context verify-dag <file|->\n       \
     spawn context preflight [--plan <file|->] [--changed-node <id>] [--contract <file>] [--protected <file>] [--touched <p1,p2,...>] [--repo-root <dir>]\n       \
     spawn handoff check <path> [--contract <sha256>] [--json]\n       \
     spawn objective retire --mission <m> --objective <n> --kind on-main|renumbered|obsolete --by <name> --reason <text>\n       \
     spawn project up --source <dir> [--gate <dir>] [--placement local|remote] [--root <dir>]\n       \
     spawn project plan --mission <N> [--dry-run]\n       \
     spawn scratch claim <dir> --agent <name> --objective <mission>/<objective> [--build <path>]... [--lease-hours <h>]\n       \
     spawn scratch renew <dir> [--lease-hours <h>]\n       \
     spawn scratch release <dir>\n       \
     spawn scratch sweep [--excuse <pid>:<start ticks>]... [--apply --expect-digest <digest>]\n       \
     spawn commit-map load <file> --source <git dir>\n       \
     spawn features scan|check [--root <dir>] [--registry <file>] [--json]\n       \
     spawn features associate --path <file> --feature <id> [--feature <id>]... [--root <dir>] [--registry <file>] [--json]\n       \
     spawn features graph [--root <dir>] [--registry <file>] [--level file|unit|feature] [--from <id|path>] [--to <id|path>] [--feature <id>] [--json]\n       \
     spawn features plan-waves [--root <dir>] [--registry <file>] [--json]\n       \
     spawn features truth [--root <dir>] [--registry <file>] [--out <path>] [--json]\n       \
     spawn cost (price set <model> (--price <input,output,cache_write,cache_read> | --price-like <model> | --price-free) | bill import (--csv <path> | --json <path>) | bill rollback <source> <document_id> | fx set <currency> <rate_to_usd> [--effective-ms <ms>] [--source <name>] | attest --receipt <path> --key-file <path>)\n       \
     spawn policy show|set|grant|revoke|account|dispatch|reconcile|audit ...   (dispatch policy, relaxation grants and atomic budget caps: spawn policy --help for each verb's flags)\n       \
     spawn grade register|list|exam|onboard|lock-grade|unlock-grade|enable|disable|calibrate|upkeep|init-topdown|status|route|replay ...   (the grading catalog: spawn grade --help for each verb's flags)\n       \
     spawn friction analyze [--window-hours N] [--repo owner/name] [--apply] [--wake-supervisor] [--json]\n       \
     spawn prov index|who|show|blast|revert|split|compose|snapshot|refs|rollback|durability ...   (file provenance: spawn prov --help for each verb's flags)\n       \
     spawn source init|list|show|sync|export ...   (internal source and metadata store: spawn source --help for each verb's flags)\n       \
     spawn config check [--config <path>] [--json]\n       \
     spawn config effective [--config <path>] [--json]\n       \
     spawn config init --data-dir <dir> [--name <name>] [--output <file>] [--from-host]\n       \
     spawn config docker-plan [--config <path>] [--data-dir <dir>] [--image <image>] [--json]\n       \
     spawn doctor [--config <path>] [--root <dir>] [--json]\n       \
     spawn status [--json] [--all]\n       \
     spawn say <agent> <message> [--session <sid>] [--key <idempotency-key>] [--json]\n       \
     spawn auth list [--config <path>] [--json]\n       \
     spawn auth add-relay <name> --url <url> (--key-env <VAR> | --key-file <PATH>) [--engines claude,codex] [--tiers L1,L2,L3] [--config <path>] [--json]\n       \
     spawn auth login <agy|claude|codex> [--profile <name>] [--config <path>]\n       \
     spawn auth check [--config <path>] [--json]\n       \
     spawn gc [--dry-run | --apply] [--json] [--db-only | --disk-only] [--rsi-dir <dir>] [--keep-releases <N>] [--queue-retention-days <N>] [--jobs-retention-days <N>] [--artifact-retention-days <N>]\n       \
     spawn gc (--host | --all) [--dry-run | --apply] [--json] [--ram-root <dir>] [--ram-ttl-minutes <N>] [--tmp-root <dir>] [--tmp-ttl-hours <N>] [--worktree-root <dir>] [--target-ttl-days <N>]\n       \
     spawn follow-up set --session <session_id> --key <key> (--in <ms> | --at <epoch_ms>) --note <note> [--json]\n       \
     spawn follow-up list [--session <session_id>] [--all] [--json]\n       \
     spawn follow-up cancel --id <id> [--json]\n       \
     spawn automation list|create|pause|resume|cancel|revoke-auth|event|tick|deliver|timeline ...\n",
    agent_cmd::agent_usage_body!("       "),
);

const HELP_HINT: &str =
    "       spawn <command> --help, or spawn help <command>: that command's verbs and flags";
const INIT_DB_USAGE: &str = "usage: spawn init-db\n      \
                             (installs or updates the SQL schema; safe to run again)";
const VERSION_USAGE: &str = "usage: spawn version   (also spawn --version or spawn -V)";

type CmdFn = fn(&[String]) -> Result<i32, String>;

struct Command {
    name: &'static str,
    aliases: &'static [&'static str],
    usage: &'static [&'static str],
    run: CmdFn,
}

const fn cmd(name: &'static str, usage: &'static [&'static str], run: CmdFn) -> Command {
    Command {
        name,
        aliases: &[],
        usage,
        run,
    }
}

const COMMANDS: &[Command] = &[
    cmd("init-db", &[INIT_DB_USAGE], init_db),
    cmd("status", &[inspect::STATUS_USAGE], |r| {
        inspect::status(&Flags::parse_with_switches(r, &["json", "all"])?)
    }),
    cmd("say", &[queue::SAY_USAGE], queue::say),
    cmd("submit", &[queue::USAGE], |r| {
        queue::submit(&Flags::parse(r)?)
    }),
    cmd("tick", &[loops::TICK_USAGE], |r| {
        loops::tick(&Flags::parse(r)?)
    }),
    cmd("loop", &[loops::LOOP_USAGE], |r| {
        long_lived();
        loops::resident_loop(&Flags::parse_with_switches(
            r,
            &["no-local-bridge", "bridge-only"],
        )?)
    }),
    cmd("serve", &[serve::USAGE], |r| {
        long_lived();
        serve::command(r)
    }),
    cmd("scorecard", &[scorecard::USAGE], scorecard::command),
    cmd("integrate", &[integrate::USAGE], |r| {
        long_lived();
        integrate::integrate(r, serve::feature_map::read_map)
    }),
    cmd("mission", &[missions::USAGE], missions::mission),
    cmd("task", &[missions::USAGE], missions::task),
    cmd("resident", &[missions::USAGE], missions::resident),
    cmd("node", &[nodes::USAGE], nodes::command),
    cmd(
        "remote-agent",
        &[remote_agent::USAGE],
        remote_agent::command,
    ),
    cmd("fleet", &[inspect::FLEET_USAGE], |_| inspect::fleet()),
    cmd("alerts", &[alerts::USAGE], alerts::command),
    cmd("alert", &[alerts::JUDGE_USAGE], alerts::alert),
    cmd(
        "backup",
        &[backup::USAGE, backup::CAS_USAGE],
        backup::command,
    ),
    cmd("store", &[backup::STORE_USAGE], backup::store_command),
    cmd("storage", &[storage::USAGE, disk::USAGE], storage::command),
    cmd("ack", &[ack::USAGE], ack::command),
    cmd("agent", &[agent_cmd::USAGE], agent_cmd::command),
    cmd("mask", &[mask::MASK_USAGE], mask::mask_command),
    cmd("mask-hook", &[mask::HOOK_USAGE], mask::hook_command),
    cmd("verify", &[verify::USAGE], verify::command),
    cmd(
        "decide",
        &[coord_cli::DECIDE_USAGE],
        coord_cli::decide_command,
    ),
    cmd(
        "context",
        &[coord_cli::CONTEXT_USAGE],
        coord_cli::context_command,
    ),
    cmd(
        "handoff",
        &[deliver::HANDOFF_USAGE],
        deliver::handoff_command,
    ),
    cmd(
        "objective",
        &[objectives::RETIRE_USAGE],
        objectives::command,
    ),
    cmd("project", &[objectives::project::USAGE], |r| {
        objectives::project::command(r, serve::feature_map::read_map)
    }),
    cmd("follow-up", &[follow_up_cli::USAGE], follow_up_cli::command),
    cmd(
        "automation",
        &[automations_cli::USAGE],
        automations_cli::command,
    ),
    cmd("commit-map", &[commit_map::USAGE], commit_map::command),
    cmd(
        "features",
        &[feature_inventory::USAGE],
        feature_inventory::command,
    ),
    cmd("cost", &[cost::USAGE], cost::command),
    cmd("policy", &[admission::USAGE], admission::command),
    cmd("grade", &[grading::USAGE], grading::command),
    cmd(
        "friction",
        &[friction_analyst::USAGE],
        friction_analyst::command,
    ),
    cmd("prov", &[provenance::USAGE], provenance::command),
    cmd(
        "source",
        &[managed_sources::USAGE],
        managed_sources::command,
    ),
    cmd("scratch", &[scratch_owner::USAGE], scratch_owner::command),
    cmd("tail", &[inspect::TAIL_USAGE], |r| {
        inspect::tail(&Flags::parse(r)?)
    }),
    cmd("run", &[engine::USAGE], engine::run),
    cmd("config", &[config_file::CONFIG_USAGE], |r| {
        config_file::config_command(None, r, &config::process_env_for_config)
    }),
    cmd("doctor", &[config_file::DOCTOR_USAGE], |r| {
        config_file::doctor_command(None, r, &config::process_env_for_config)
    }),
    cmd("auth", &[auth::USAGE], auth::command),
    cmd("gc", &[gc::USAGE], gc::command),
    Command {
        name: "version",
        aliases: &["--version", "-V"],
        usage: &[VERSION_USAGE],
        run: version,
    },
];

fn main() {
    spawn_core::server_error::register_compiled_build_sha(option_env!("SPAWN_BUILD_SHA"));
    spawn_core::server_error::register_compiled_build_version(option_env!("SPAWN_BUILD_VERSION"));
    spawn_core::server_error::install_default();
    let code = match dispatch() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("spawn: {error}");
            1
        }
    };
    std::process::exit(code);
}

fn long_lived() {
    if let Err(e) = spawn_host::undumpable() {
        eprintln!("spawn: {e}; this process's environment stays readable to its user");
    }
}

fn init_db(_rest: &[String]) -> Result<i32, String> {
    open_store()?.migrate().map_err(|e| e.to_string())?;
    println!("spawn: schema installed");
    Ok(0)
}

fn version(rest: &[String]) -> Result<i32, String> {
    if let Some(word) = rest.first() {
        return Err(format!("unexpected argument {word}"));
    }
    let ver = spawn_core::server_error::compiled_build_version_or(env!("CARGO_PKG_VERSION"));
    println!(
        "{}",
        format_version(ver, spawn_core::server_error::compiled_build_sha())
    );
    Ok(0)
}

fn format_version(ver: &str, sha: Option<&str>) -> String {
    match sha.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sha) => format!("spawn {ver} ({sha})"),
        None => format!("spawn {ver}"),
    }
}

fn find(word: &str) -> Option<&'static Command> {
    COMMANDS
        .iter()
        .find(|c| c.name == word || c.aliases.contains(&word))
}

fn contract_commands() -> impl Iterator<Item = &'static str> {
    USAGE
        .split_once('<')
        .and_then(|(_, r)| r.strip_suffix('>'))
        .unwrap_or_default()
        .split('|')
}

struct Entry {
    synopsis: &'static str,
    notes: Vec<&'static str>,
}

fn entries(usage: &'static str) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    for line in usage.lines() {
        let text = line.trim_start();
        let text = text.strip_prefix("usage:").map_or(text, str::trim_start);
        if text.starts_with("spawn ") {
            out.push(Entry {
                synopsis: text,
                notes: Vec::new(),
            });
        } else if let Some(entry) = out.last_mut()
            && !text.is_empty()
        {
            entry.notes.push(line);
        }
    }
    out
}

fn command_of(synopsis: &str) -> Option<&str> {
    synopsis.split_whitespace().nth(1)
}

fn verbs(synopsis: &str) -> Vec<&str> {
    match synopsis.split_whitespace().nth(2) {
        Some(w) if w.starts_with(|c: char| c.is_ascii_lowercase()) => w.split('|').collect(),
        _ => Vec::new(),
    }
}

fn own_entries(command: &Command) -> Vec<Entry> {
    command
        .usage
        .iter()
        .flat_map(|u| entries(u))
        .filter(|e| command_of(e.synopsis) == Some(command.name))
        .collect()
}

fn own_verbs(command: &Command) -> Vec<&'static str> {
    let mut all = Vec::new();
    for entry in own_entries(command) {
        for v in verbs(entry.synopsis) {
            if !all.contains(&v) {
                all.push(v);
            }
        }
    }
    all
}

fn database_note() -> String {
    format!(
        "Most commands need SPAWN_DATABASE_URL; {}.",
        config::DATABASE_URL_SOURCE
    )
}

fn contract_index() -> String {
    contract_commands()
        .filter_map(find)
        .map(|c| match own_entries(c).as_slice() {
            [one] => format!("       {}", one.synopsis),
            _ => format!("       spawn {} {} ...", c.name, own_verbs(c).join("|")),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn full_usage() -> String {
    format!(
        "{USAGE}\n{}\n{MORE_USAGE}\n{HELP_HINT}\n\n{}",
        contract_index(),
        database_note()
    )
}

fn command_usage(command: &Command) -> String {
    let mut lines = Vec::new();
    for e in own_entries(command) {
        lines.push(format!("  {}", e.synopsis));
        lines.extend(e.notes.iter().map(|n| (*n).to_string()));
    }
    format!("{USAGE}\n\n{}\n\n{}", lines.join("\n"), database_note())
}

fn help(command: &str, rest: &[String]) -> String {
    let named = match command {
        "help" => rest.first().map(String::as_str),
        "--help" | "-h" => None,
        other => Some(other),
    };
    named.and_then(find).map_or_else(full_usage, command_usage)
}

fn help_requested(command: &str, rest: &[String]) -> bool {
    if matches!(command, "--help" | "-h" | "help") {
        return true;
    }
    if matches!(command, "run" | "ack") {
        return rest.first().is_some_and(|w| w == "--help");
    }
    rest.iter()
        .take_while(|w| w.as_str() != "--")
        .any(|w| w == "--help")
}

const CONFIG_APPLIED_ENV: &str = "__SPAWN_CONFIG_APPLIED";

fn parse_global_config(
    arguments: &mut std::iter::Peekable<impl Iterator<Item = String>>,
) -> Result<Option<String>, String> {
    let mut cli_config = None;
    while let Some(arg) = arguments.peek() {
        if arg == "--config" || arg == "-c" {
            let flag = arguments.next().expect("peeked");
            let val = arguments
                .next()
                .ok_or_else(|| format!("{flag} needs a value"))?;
            if val.starts_with('-') && val != "-" {
                return Err(format!("{flag} needs a value, found {val}"));
            }
            cli_config = Some(val);
        } else if let Some((flag, val)) = arg
            .strip_prefix("--config=")
            .map(|v| ("--config", v))
            .or_else(|| arg.strip_prefix("-c=").map(|v| ("-c", v)))
        {
            if val.is_empty() {
                return Err(format!("{flag} needs a value"));
            }
            cli_config = Some(val.to_string());
            arguments.next();
        } else {
            break;
        }
    }
    Ok(cli_config)
}

pub(crate) fn dispatch() -> Result<i32, String> {
    let mut arguments = std::env::args().skip(1).peekable();
    let cli_config = parse_global_config(&mut arguments)?;
    let Some(command) = arguments.next() else {
        return Err(full_usage());
    };
    let rest: Vec<String> = arguments.collect();
    if help_requested(&command, &rest) {
        println!("{}", help(&command, &rest));
        return Ok(0);
    }
    let Some(row) = find(&command) else {
        return Err(format!("unknown command {command}"));
    };
    match row.name {
        "config" => {
            return config_file::config_command(
                cli_config.as_deref(),
                &rest,
                &config::process_env_for_config,
            );
        }
        "doctor" => {
            return config_file::doctor_command(
                cli_config.as_deref(),
                &rest,
                &config::process_env_for_config,
            );
        }
        "auth" => return auth::command_with_config(cli_config.as_deref(), &rest),
        _ => {}
    }
    let stateless_ctx = row.name == "context"
        && rest.first().is_some_and(|s| {
            matches!(
                s.as_str(),
                "preflight" | "plan-waves" | "verify-dag" | "verify-chain"
            )
        });
    let effective = cli_config.or_else(|| {
        (!stateless_ctx)
            .then(|| env_value("SPAWN_CONFIG"))
            .flatten()
    });
    if let Some(config_path) = effective
        && !matches!(
            row.name,
            "version" | "run" | "ack" | "mask" | "mask-hook" | "handoff"
        )
        && env_value(CONFIG_APPLIED_ENV).as_deref() != Some(config_path.as_str())
    {
        return config_file::exec_with_config(
            std::path::Path::new(&config_path),
            &command,
            &rest,
            CONFIG_APPLIED_ENV,
            &config::process_env_for_config,
        );
    }
    (row.run)(&rest)
}

#[cfg(test)]
mod tests {
    use super::{
        COMMANDS, Command, HELP_HINT, MORE_USAGE, USAGE, command_of, contract_commands, entries,
        find, format_version, full_usage, help, help_requested, missions, own_entries, own_verbs,
        verbs,
    };

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn help_is_asked_at_the_top_and_after_a_command_but_not_of_a_program() {
        for command in ["--help", "-h", "help"] {
            assert!(help_requested(command, &[]), "{command}");
        }
        assert!(help_requested("task", &words("--help")));
        assert!(help_requested("task", &words("assign --help")));
        assert!(help_requested("fleet", &words("--help")));
        assert!(help_requested("run", &words("--help")));
        assert!(help_requested("ack", &words("--help")));
        assert!(!help_requested("ack", &words("12 declined see --help")));
        assert!(!help_requested("ack", &words("12 done --help works now")));
        assert!(!help_requested("task", &words("accept --id 3")));
        assert!(!help_requested("run", &words("claude --help")));
        assert!(!help_requested("run", &words("-- claude --help")));
        assert!(!help_requested(
            "mask-hook",
            &words("--values f -- x --help")
        ));
        assert!(!help_requested("nonsense", &[]));
    }

    #[test]
    fn the_whole_usage_says_where_the_database_setting_comes_from() {
        let usage = full_usage();
        assert!(usage.starts_with(USAGE), "{usage}");
        assert!(usage.contains(MORE_USAGE), "{usage}");
        assert!(usage.contains("SPAWN_DATABASE_URL"), "{usage}");
        assert!(usage.contains("spawn.env"), "{usage}");
    }

    #[test]
    fn the_usage_names_the_backup_command() {
        assert!(
            MORE_USAGE.contains("spawn backup dump|bundle|verify"),
            "{MORE_USAGE}"
        );
        assert!(
            !USAGE.contains("backup"),
            "the contract's line stays as it was"
        );
    }

    #[test]
    fn the_usage_names_the_node_command_after_the_contracts_line() {
        for line in [
            "spawn node list [--json]",
            "spawn node drain|undrain|remove <name>",
            "spawn node enroll-token <name>",
            "spawn node revoke <name>",
        ] {
            assert!(MORE_USAGE.contains(line), "{line}: {MORE_USAGE}");
        }
        for retired in [
            "spawn node serve",
            "spawn node register",
            "spawn node coord",
            "spawn node connect",
            "spawn node add",
            "spawn node probe",
            "--ssh",
            "--via",
            "--tcp",
            "--udp",
            "--coord",
        ] {
            assert!(!MORE_USAGE.contains(retired), "{retired}: {MORE_USAGE}");
        }
        assert!(
            !USAGE.contains("node"),
            "the contract's line stays as it was"
        );
    }

    #[test]
    fn the_usage_names_the_alerts_command() {
        assert!(
            MORE_USAGE.contains("spawn alerts --once")
                && MORE_USAGE.contains("spawn alerts --follow"),
            "{MORE_USAGE}"
        );
        assert!(
            !USAGE.contains("alerts"),
            "the contract's line stays as it was"
        );
    }

    #[test]
    fn the_usage_names_the_owners_judgement_of_an_alert() {
        assert!(
            MORE_USAGE.contains("spawn alert judge <key> [<key>...] right|false|stale|duplicate"),
            "{MORE_USAGE}"
        );
        assert!(
            !USAGE.contains("judge"),
            "the contract's line stays as it was"
        );
    }

    #[test]
    fn the_usage_names_the_ack_after_the_contracts_line() {
        assert!(
            MORE_USAGE.contains("spawn ack <command id> done|declined [<why>]"),
            "{MORE_USAGE}"
        );
        assert!(
            !USAGE.contains("ack"),
            "the contract's line stays as it was"
        );
    }

    #[test]
    fn the_usage_names_the_features_graph_after_the_contracts_line() {
        assert!(
            MORE_USAGE.contains("spawn features scan|check ")
                && MORE_USAGE.contains("spawn features graph [--root <dir>]"),
            "{MORE_USAGE}"
        );
        assert!(
            !USAGE.contains("features"),
            "the contract's line stays as it was"
        );
    }

    #[test]
    fn the_usage_names_the_scorecard_on_a_line_of_its_own() {
        assert!(MORE_USAGE.trim_start().starts_with("spawn scorecard "));
        assert!(
            !USAGE.contains("scorecard"),
            "the contract's line stays as it was"
        );
    }

    #[test]
    fn the_usage_names_each_command_once_and_no_removed_one() {
        let list = USAGE
            .split_once('<')
            .and_then(|(_, rest)| rest.strip_suffix('>'))
            .expect("usage: spawn <a|b|…>");
        let words: Vec<&str> = list.split('|').collect();
        let mut unique = words.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), words.len(), "a command listed twice: {list}");
        for removed in ["dispatch", "charter", "hook", "corpus", "judge", "secret"] {
            assert!(
                !words.contains(&removed),
                "{removed} is no longer a command"
            );
        }
        for core in [
            "loop",
            "integrate",
            "mission",
            "task",
            "fleet",
            "tail",
            "run",
        ] {
            assert!(words.contains(&core), "{core} is a core command");
        }
    }

    /// A synopsis without the note after it (`   (owner only)`).
    fn bare(synopsis: &str) -> &str {
        synopsis
            .split_once("   (")
            .map_or(synopsis, |(bare, _)| bare)
            .trim_end()
    }

    /// The commands whose usage is on lines after the contract's.
    fn after_the_contracts_line() -> impl Iterator<Item = &'static Command> {
        COMMANDS
            .iter()
            .filter(|command| !contract_commands().any(|word| word == command.name))
    }

    /// The lines after the contract's line, trimmed.
    fn more_lines() -> impl Iterator<Item = &'static str> {
        MORE_USAGE.lines().map(str::trim)
    }

    #[test]
    fn every_line_after_the_contracts_line_is_its_commands_own_usage() {
        for line in more_lines() {
            let name = command_of(line).unwrap_or_else(|| panic!("no command: {line}"));
            let command = find(name).unwrap_or_else(|| panic!("{name} is no command: {line}"));
            let own = own_entries(command);
            let exact = own.iter().any(|entry| bare(entry.synopsis) == bare(line));
            let summary = bare(line).strip_suffix(" ...").unwrap_or(bare(line))
                == format!("spawn {name} {}", own_verbs(command).join("|"));
            assert!(
                exact || summary,
                "{line}\nis neither a line of spawn {name}'s own usage nor all its verbs:\n{}",
                own.iter()
                    .map(|entry| entry.synopsis)
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
    }

    #[test]
    fn every_verb_of_a_command_after_the_contracts_line_is_on_its_lines() {
        for command in after_the_contracts_line() {
            let named: Vec<&str> = more_lines()
                .filter(|line| command_of(line) == Some(command.name))
                .flat_map(verbs)
                .collect();
            assert!(
                more_lines().any(|line| command_of(line) == Some(command.name)),
                "spawn {} has no line after the contract's",
                command.name
            );
            for verb in own_verbs(command) {
                assert!(
                    named.contains(&verb),
                    "spawn {} {verb} is in its usage but not after the contract's line",
                    command.name
                );
            }
        }
    }

    #[test]
    fn the_table_holds_every_command_of_the_usage_once_and_no_retired_word() {
        for word in contract_commands() {
            assert!(find(word).is_some(), "{word} is on the contract's line");
        }
        for line in more_lines() {
            let name = command_of(line).expect("a command");
            assert!(find(name).is_some(), "{name}: {line}");
        }
        let mut words: Vec<&str> = COMMANDS
            .iter()
            .flat_map(|command| {
                std::iter::once(command.name).chain(command.aliases.iter().copied())
            })
            .collect();
        let all = words.len();
        words.sort_unstable();
        words.dedup();
        assert_eq!(words.len(), all, "a word names two rows: {words:?}");
        for removed in ["dispatch", "charter", "hook", "corpus", "judge", "secret"] {
            assert!(
                find(removed).is_none(),
                "{removed} stays an unknown command"
            );
        }
        assert_eq!(COMMANDS.len(), 48, "the commands: {words:?}");
    }

    #[test]
    fn the_usage_names_the_storage_command_after_the_contracts_line() {
        for line in [
            "spawn storage reconcile [--root <dir>] [--cas-dir <dir>] [--reason <prefix>] [--json]",
            "spawn storage gc [--root <dir>] [--cas-dir <dir>] [--grace-secs <secs>] [--json]",
            "spawn storage verify-bundle --bundle <output-path> [--project <name>] [--repo <bare repo>] [--root <dir>] [--cas-dir <dir>] [--json]",
            "spawn storage disks [--json]",
        ] {
            assert!(MORE_USAGE.contains(line), "{line}: {MORE_USAGE}");
        }
        assert!(!MORE_USAGE.contains("cutover"), "{MORE_USAGE}");
        assert!(!MORE_USAGE.contains("--rollback"), "{MORE_USAGE}");
        assert!(
            !USAGE.contains("storage"),
            "the contract's line stays as it was: {USAGE}"
        );
    }

    #[test]
    fn the_usage_names_the_gc_command_after_the_contracts_line() {
        assert!(
            MORE_USAGE
                .contains("spawn gc [--dry-run | --apply] [--json] [--db-only | --disk-only]"),
            "{MORE_USAGE}"
        );
        assert!(
            MORE_USAGE.contains(
                "spawn gc (--host | --all) [--dry-run | --apply] [--json] [--ram-root <dir>]"
            ),
            "{MORE_USAGE}"
        );
        assert!(
            !USAGE.contains("gc"),
            "the contract's line stays as it was: {USAGE}"
        );
    }

    #[test]
    fn the_usage_names_the_agent_command_after_the_contracts_line() {
        for line in [
            "spawn agent ls [--all] [--socket <path>] [--json]",
            "spawn agent snapshot <addr> [--socket <path>] [--json]",
            "spawn agent events <addr> [--limit <n>] [--after-key <key>] [--follow] [--interval <dur>] [--persist] [--socket <path>] [--json]",
            "spawn agent send <addr> [<text>] [--if-guard <hash> | --force] [--mode auto|steer|queue|interrupt] [--key <idempotency-key>] [--socket <path>] [--json]",
            "spawn agent keys <addr> <chord...> [--if-guard <hash>] [--socket <path>] [--json]",
            "spawn agent interrupt <addr> [--timeout <duration>] [--socket <path>] [--json]",
            "spawn agent wait <addr> [--timeout <duration>] [--after-turn <n>] [--output <text>] [--socket <path>] [--json]",
            "spawn agent queue <list|get|add|edit|reorder|promote|requeue|cancel|drain> <addr> [...] [--socket <path>] [--json]",
        ] {
            assert!(MORE_USAGE.contains(line), "{line}: {MORE_USAGE}");
        }
        assert!(!MORE_USAGE.contains("--submit"), "{MORE_USAGE}");
        assert!(
            !USAGE.contains("agent"),
            "the contract's line stays as it was: {USAGE}"
        );
    }

    #[test]
    fn the_usage_names_the_auth_command_after_the_contracts_line() {
        for line in [
            "spawn auth list [--config <path>] [--json]",
            "spawn auth add-relay <name> --url <url>",
            "spawn auth login <agy|claude|codex>",
            "spawn auth check [--config <path>] [--json]",
        ] {
            assert!(MORE_USAGE.contains(line), "{line}: {MORE_USAGE}");
        }
        assert!(
            !USAGE.contains("auth"),
            "the contract's line stays as it was: {USAGE}"
        );
    }

    #[test]
    fn the_usage_names_status_and_say_after_the_contracts_line() {
        assert!(MORE_USAGE.contains("spawn status [--json]"), "{MORE_USAGE}");
        assert!(
            MORE_USAGE.contains(
                "spawn say <agent> <message> [--session <sid>] [--key <idempotency-key>] [--json]"
            ),
            "{MORE_USAGE}"
        );
        assert!(
            !USAGE.contains("status") && !USAGE.contains("say"),
            "the contract's line stays as it was: {USAGE}"
        );
    }

    #[test]
    fn min_git_matches_config_module() {
        assert_eq!(super::config_file::MIN_GIT, super::config::MIN_GIT);
    }

    #[test]
    fn every_command_has_its_own_lines_in_its_usage() {
        for command in COMMANDS {
            assert!(
                !own_entries(command).is_empty(),
                "spawn {} has no line of its own in its usage",
                command.name
            );
        }
        // The one usage the mission layer shares is split whole among its
        // three commands.
        let shared = entries(missions::USAGE).len();
        let split: usize = ["mission", "task", "resident"]
            .into_iter()
            .map(|name| own_entries(find(name).expect(name)).len())
            .sum();
        assert_eq!(split, shared);
    }

    #[test]
    fn a_commands_help_is_the_contracts_line_then_its_own_usage() {
        let asked = vec!["--help".to_string()];
        for command in COMMANDS {
            let text = help(command.name, &asked);
            assert!(text.starts_with(USAGE), "{text}");
            assert!(
                text.contains("SPAWN_DATABASE_URL") && text.contains("spawn.env"),
                "{text}"
            );
            for entry in own_entries(command) {
                assert!(text.contains(entry.synopsis), "{}: {text}", command.name);
            }
            for line in text.lines().skip(1).map(str::trim) {
                if let Some(other) = line.strip_prefix("spawn ") {
                    assert!(
                        other.starts_with(&format!("{} ", command.name)) || other == command.name,
                        "spawn {}'s help names another command: {line}",
                        command.name
                    );
                }
            }
            assert_eq!(text, help("help", &[command.name.to_string()]));
        }
        let mission = help("mission", &asked);
        assert!(mission.contains("spawn mission add --text"), "{mission}");
        assert!(!mission.contains("spawn task assign"), "{mission}");
        let task = help("task", &["accept".to_string(), "--help".to_string()]);
        assert!(task.contains("spawn task accept --id N"), "{task}");
        assert!(!task.contains("spawn mission add"), "{task}");
        for whole in [
            help("--help", &[]),
            help("-h", &[]),
            help("help", &[]),
            help("help", &["nonsense".to_string()]),
            help("nonsense", &asked),
        ] {
            assert_eq!(whole, full_usage());
        }
    }

    #[test]
    fn the_whole_usage_has_a_line_per_contract_command_and_points_at_their_help() {
        let usage = full_usage();
        let lines: Vec<&str> = usage.lines().map(str::trim).collect();
        for word in contract_commands() {
            assert!(
                lines
                    .iter()
                    .any(|line| command_of(line) == Some(word) && line.starts_with("spawn ")),
                "{word}: {usage}"
            );
        }
        assert!(
            usage.contains(
                "spawn mission add|configure|objectives|pause|resume|push|pushes|moved|landing|deployed|hold|release|list|show|close ..."
            ),
            "{usage}"
        );
        assert!(usage.contains(HELP_HINT), "{usage}");
        assert!(usage.contains("spawn task assign|accept|"), "{usage}");
    }

    #[test]
    fn the_five_drifts_are_fixed() {
        for line in [
            "spawn backup cas snapshot|restore|verify|key-of",
            "spawn store plan --area",
            "[--only missions|controllers|transcripts|sync]",
            "spawn features associate --path <file> --feature <id>",
        ] {
            assert!(MORE_USAGE.contains(line), "{line}: {MORE_USAGE}");
        }
    }

    #[test]
    fn version_answers_to_its_flag_spellings() {
        for word in ["version", "--version", "-V"] {
            assert_eq!(find(word).map(|command| command.name), Some("version"));
        }
        assert!(!help_requested("--version", &[]));
    }

    #[test]
    fn version_line_appends_trimmed_build_sha() {
        assert_eq!(format_version("0.1.0", None), "spawn 0.1.0");
        assert_eq!(
            format_version("0.1.1458", Some("  a1b2c3d4e5f6  ")),
            "spawn 0.1.1458 (a1b2c3d4e5f6)"
        );
        assert_eq!(format_version("0.1.1458", Some("   ")), "spawn 0.1.1458");
    }
}
