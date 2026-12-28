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
mod envelope;
mod feature_closure;
mod feature_inventory;
mod feature_landings;
mod feature_observe;
mod feature_priority;
mod feature_sync;
mod feature_verify;
mod follow_up_cli;
mod follow_up_files;
mod friction_analyst;
mod gate;
mod gc;
mod grading;
mod guardian_judge;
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
mod ops;
mod provenance;
mod push;
mod raw_archive;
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
#[cfg(test)]
mod test_scratch;
mod text_util;
mod toml_parser;
mod verify;

pub(crate) use config::{Flags, env_or, env_value, open_store};

use commands::{engine, inspect, loops, queue, swe_dataset};

const USAGE: &str = "usage: spawn <init-db|submit|tick|loop|mission|task|resident|integrate|serve|fleet|tail|run|version>";

const MORE_USAGE: &str = concat!(
    "       spawn scorecard [--mission N] [--since <time>] [--until <time>] [--json] [--root <dir>]\n       \
     spawn scorecard delivery [--mission N] [--since <time>] [--until <time>] [--json] [--tasks]\n       \
     spawn node list [--json]\n       \
     spawn node drain|undrain|remove <name>\n       \
     spawn node enroll-token <name> [--cell <cell>] [--primary-pubkey <base64url> | --primary-pubkey-file <path>]\n       \
     spawn node revoke <name>\n       \
     spawn node release <tag> [--dir <path>] [--build-sha <sha>]\n       \
     spawn node release off\n       \
     spawn node toolchain set --manifest <path>\n       \
     spawn node toolchain off\n       \
     spawn node toolchain status [--json]\n       \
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
     spawn raw-archive pubkey|keygen|list|export|decrypt ...   (source-encrypted SRW1 raw session archive: spawn raw-archive --help for each verb's flags)\n       \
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
     spawn context preflight [--plan <file|->] [--changed-node <id>] [--contract <file>] [--protected <file>] [--touched <p1,p2,...>] [--repo-root <dir>] [--git-base <ref>] [--intent <file|->]\n       \
     spawn context intent check [--require-leaf-oracles] [--json] <file|->\n       \
     spawn context intent adversarial-brief --node <id> [--json] <file|->\n       \
     spawn context intent witness-from-delivery [--since <time>] [--until <time>] [--mission N] [--format dsl|json] [--json]\n       \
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
     spawn cost (price set <model> (--price <input,output,cache_write,cache_read> | --price-like <model> | --price-free) | bill import (--csv <path> | --json <path>) | bill rollback <source> <document_id> | fx set <currency> <rate_to_usd> [--effective-ms <ms>] [--source <name>] | attest --receipt <path> --key-file <path> | usage-ingest --node <slug> --stdin)\n       \
     spawn policy show|set|grant|revoke|account|dispatch|reconcile|audit ...   (dispatch policy, relaxation grants and atomic budget caps: spawn policy --help for each verb's flags)\n       \
     spawn grade register|list|exam|onboard|lock-grade|unlock-grade|enable|disable|calibrate|upkeep|init-topdown|status|route|replay|diagnose|eval-router ...   (the grading catalog: spawn grade --help for each verb's flags)\n       \
     spawn friction analyze [--window-hours N] [--sink spawn|github] [--scope <label>] [--repo owner/name] [--apply] [--wake-supervisor] [--json]\n       \
     spawn prov index|who|show|blast|revert|split|compose|snapshot|refs|rollback|durability ...   (file provenance: spawn prov --help for each verb's flags)\n       \
     spawn source init|list|show|sync|export ...   (internal source and metadata store: spawn source --help for each verb's flags)\n       \
     spawn config check [--config <path>] [--json]\n       \
     spawn config effective [--config <path>] [--json]\n       \
     spawn config init --data-dir <dir> [--name <name>] [--output <file>] [--from-host]\n       \
     spawn config docker-plan [--config <path>] [--data-dir <dir>] [--image <image>] [--json]\n       \
     spawn doctor [--config <path>] [--root <dir>] [--json]\n       \
     spawn status [--json] [--all]\n       \
     spawn trace --task <id> [--json]\n       spawn trace --summary [--since <90s|30m|2h|1d|ms>] [--json]\n       \
     spawn dataset export --out <dir>   (private redacted SWE trajectory JSONL + summary; spawn dataset export --help for flags)\n       \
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
     spawn automation list|create|pause|resume|cancel|revoke-auth|event|tick|deliver|timeline ...\n       \
     spawn ops maintenance|patrol|credential-health|relay|upgrade|watchdog|controller ...\n",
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
    cmd("raw-archive", &[raw_archive::USAGE], raw_archive::command),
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
    cmd("trace", &[inspect::TRACE_USAGE], |r| {
        inspect::trace(&Flags::parse_with_switches(r, &["json", "summary"])?)
    }),
    cmd("dataset", &[swe_dataset::USAGE], swe_dataset::command),
    cmd("run", &[engine::USAGE], engine::run),
    cmd("config", &[config_file::CONFIG_USAGE], |r| {
        config_file::config_command(None, r, &config::process_env_for_config)
    }),
    cmd("doctor", &[config_file::DOCTOR_USAGE], |r| {
        config_file::doctor_command(None, r, &config::process_env_for_config)
    }),
    cmd("auth", &[auth::USAGE], auth::command),
    cmd("gc", &[gc::USAGE], gc::command),
    cmd("ops", &[ops::USAGE], ops::command),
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
    fn cli_help_usage_contract_and_version_matrix() {
        for (cmd, args, want) in [
            ("--help", "", true),
            ("-h", "", true),
            ("help", "", true),
            ("task", "--help", true),
            ("task", "assign --help", true),
            ("fleet", "--help", true),
            ("run", "--help", true),
            ("ack", "--help", true),
            ("ack", "12 declined see --help", false),
            ("ack", "12 done --help works now", false),
            ("task", "accept --id 3", false),
            ("run", "claude --help", false),
            ("run", "-- claude --help", false),
            ("mask-hook", "--values f -- x --help", false),
            ("nonsense", "", false),
            ("--version", "", false),
        ] {
            assert_eq!(help_requested(cmd, &words(args)), want, "{cmd} {args}");
        }

        let usage = full_usage();
        assert!(usage.starts_with(USAGE) && usage.contains(MORE_USAGE));
        assert!(usage.contains("SPAWN_DATABASE_URL") && usage.contains("spawn.env"));
        assert!(MORE_USAGE.trim_start().starts_with("spawn scorecard "));
        for required in [
            "spawn backup dump|bundle|verify",
            "spawn backup cas snapshot|restore|verify|key-of",
            "spawn store plan --area",
            "[--only missions|controllers|transcripts|sync]",
            "spawn features associate --path <file> --feature <id>",
            "spawn node list [--json]",
            "spawn node drain|undrain|remove <name>",
            "spawn node enroll-token <name>",
            "spawn node revoke <name>",
            "spawn alerts --once",
            "spawn alerts --follow",
            "spawn alert judge <key> [<key>...] right|false|stale|duplicate",
            "spawn ack <command id> done|declined [<why>]",
            "spawn features scan|check ",
            "spawn features graph [--root <dir>]",
            "spawn storage reconcile [--root <dir>] [--cas-dir <dir>] [--reason <prefix>] [--json]",
            "spawn storage gc [--root <dir>] [--cas-dir <dir>] [--grace-secs <secs>] [--json]",
            "spawn storage verify-bundle --bundle <output-path> [--project <name>] [--repo <bare repo>] [--root <dir>] [--cas-dir <dir>] [--json]",
            "spawn storage disks [--json]",
            "spawn gc [--dry-run | --apply] [--json] [--db-only | --disk-only]",
            "spawn gc (--host | --all) [--dry-run | --apply] [--json] [--ram-root <dir>]",
            "spawn agent ls [--all] [--socket <path>] [--json]",
            "spawn agent snapshot <addr> [--socket <path>] [--json]",
            "spawn agent events <addr> [--limit <n>] [--after-key <key>] [--follow] [--interval <dur>] [--persist] [--socket <path>] [--json]",
            "spawn agent send <addr> [<text>] [--if-guard <hash> | --force] [--mode auto|steer|queue|interrupt] [--key <idempotency-key>] [--socket <path>] [--json]",
            "spawn agent keys <addr> <chord...> [--if-guard <hash>] [--socket <path>] [--json]",
            "spawn agent interrupt <addr> [--timeout <duration>] [--socket <path>] [--json]",
            "spawn agent wait <addr> [--timeout <duration>] [--after-turn <n>] [--output <text>] [--socket <path>] [--json]",
            "spawn agent queue <list|get|add|edit|reorder|promote|requeue|cancel|drain> <addr> [...] [--socket <path>] [--json]",
            "spawn auth list [--config <path>] [--json]",
            "spawn auth add-relay <name> --url <url>",
            "spawn auth login <agy|claude|codex>",
            "spawn auth check [--config <path>] [--json]",
            "spawn status [--json]",
            "spawn say <agent> <message> [--session <sid>] [--key <idempotency-key>] [--json]",
        ] {
            assert!(MORE_USAGE.contains(required), "missing {required}");
        }
    }

    #[test]
    fn cli_usage_retired_contract_and_version_matrix() {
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
            "cutover",
            "--rollback",
            "--submit",
        ] {
            assert!(!MORE_USAGE.contains(retired), "retired {retired}");
        }
        for post_contract in [
            "backup",
            "node",
            "alerts",
            "judge",
            "ack",
            "features",
            "scorecard",
            "storage",
            "gc",
            "agent",
            "auth",
            "status",
            "say",
        ] {
            assert!(
                !USAGE.contains(post_contract),
                "contract line drift: {post_contract}"
            );
        }

        let list = USAGE
            .split_once('<')
            .and_then(|(_, r)| r.strip_suffix('>'))
            .unwrap();
        let words: Vec<&str> = list.split('|').collect();
        let mut uniq = words.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), words.len());
        for removed in ["dispatch", "charter", "hook", "corpus", "judge", "secret"] {
            assert!(!words.contains(&removed) && find(removed).is_none());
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
            assert!(words.contains(&core));
        }

        assert_eq!(super::config_file::MIN_GIT, super::config::MIN_GIT);
        for word in ["version", "--version", "-V"] {
            assert_eq!(find(word).map(|c| c.name), Some("version"));
        }
        assert_eq!(format_version("0.1.0", None), "spawn 0.1.0");
        assert_eq!(
            format_version("0.1.1458", Some("  a1b2c3d4e5f6  ")),
            "spawn 0.1.1458 (a1b2c3d4e5f6)"
        );
        assert_eq!(format_version("0.1.1458", Some("   ")), "spawn 0.1.1458");
    }

    fn bare(synopsis: &str) -> &str {
        synopsis
            .split_once("   (")
            .map_or(synopsis, |(b, _)| b)
            .trim_end()
    }

    fn after_the_contracts_line() -> impl Iterator<Item = &'static Command> {
        COMMANDS
            .iter()
            .filter(|c| !contract_commands().any(|word| word == c.name))
    }

    fn more_lines() -> impl Iterator<Item = &'static str> {
        MORE_USAGE.lines().map(str::trim)
    }

    #[test]
    fn command_table_own_usage_and_per_command_help_contract() {
        for line in more_lines() {
            let name = command_of(line).unwrap_or_else(|| panic!("no command: {line}"));
            let command = find(name).unwrap_or_else(|| panic!("{name} is no command: {line}"));
            let own = own_entries(command);
            let exact = own.iter().any(|entry| bare(entry.synopsis) == bare(line));
            let summary = bare(line).strip_suffix(" ...").unwrap_or(bare(line))
                == format!("spawn {name} {}", own_verbs(command).join("|"));
            assert!(exact || summary, "{line}");
        }
        for command in after_the_contracts_line() {
            let named: Vec<&str> = more_lines()
                .filter(|line| command_of(line) == Some(command.name))
                .flat_map(verbs)
                .collect();
            assert!(more_lines().any(|line| command_of(line) == Some(command.name)));
            for verb in own_verbs(command) {
                assert!(named.contains(&verb), "spawn {} {verb}", command.name);
            }
        }
        for word in contract_commands() {
            assert!(find(word).is_some(), "{word}");
        }
        let mut all_words: Vec<&str> = COMMANDS
            .iter()
            .flat_map(|c| std::iter::once(c.name).chain(c.aliases.iter().copied()))
            .collect();
        let n = all_words.len();
        all_words.sort_unstable();
        all_words.dedup();
        assert_eq!((all_words.len(), COMMANDS.len()), (n, 52));

        for command in COMMANDS {
            assert!(!own_entries(command).is_empty(), "{}", command.name);
        }
        let split: usize = ["mission", "task", "resident"]
            .into_iter()
            .map(|name| own_entries(find(name).expect(name)).len())
            .sum();
        assert_eq!(split, entries(missions::USAGE).len());

        let asked = vec!["--help".to_string()];
        for command in COMMANDS {
            let text = help(command.name, &asked);
            assert!(
                text.starts_with(USAGE)
                    && text.contains("SPAWN_DATABASE_URL")
                    && text.contains("spawn.env")
            );
            for entry in own_entries(command) {
                assert!(text.contains(entry.synopsis), "{}", command.name);
            }
            for line in text.lines().skip(1).map(str::trim) {
                if let Some(other) = line.strip_prefix("spawn ") {
                    assert!(
                        other.starts_with(&format!("{} ", command.name)) || other == command.name
                    );
                }
            }
            assert_eq!(text, help("help", &[command.name.to_string()]));
        }
        let mission = help("mission", &asked);
        assert!(
            mission.contains("spawn mission add --text") && !mission.contains("spawn task assign")
        );
        let task = help("task", &["accept".into(), "--help".into()]);
        assert!(task.contains("spawn task accept --id N") && !task.contains("spawn mission add"));
        for whole in [
            help("--help", &[]),
            help("-h", &[]),
            help("help", &[]),
            help("help", &["nonsense".into()]),
            help("nonsense", &asked),
        ] {
            assert_eq!(whole, full_usage());
        }

        let usage = full_usage();
        let lines: Vec<&str> = usage.lines().map(str::trim).collect();
        for word in contract_commands() {
            assert!(
                lines
                    .iter()
                    .any(|l| command_of(l) == Some(word) && l.starts_with("spawn "))
            );
        }
        assert!(
            usage.contains(
                "spawn mission add|configure|objectives|pause|resume|resync-d6|push|pushes|moved|landing|deployed|hold|release|list|show|close ..."
            ) && usage.contains(HELP_HINT)
                && usage.contains("spawn task assign|accept|")
        );
    }
}
