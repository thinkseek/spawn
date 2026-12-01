//! Claude Code's settings, arguments and session id as the Bridge starts
//! it ([`claude_settings`], [`claude_arguments`], [`claude_session_id`]).

use serde_json::json;

use super::config::ModelRelay;
use super::deny::CREDENTIAL_DENY;
use crate::driver::NativeSession;
use crate::event::ModelProfile;
use crate::id::ExecutionId;

/// What under a Claude Code directory holds a secret (issue #78), relative
/// to it, as Read and Edit rules name it: settings (the gateway key), the
/// login (`.credentials.json`, `.claude.json`), backups, the peer sessions'
/// records and environments, keys, the prompt history, MCP auth state, the
/// IDE locks (their auth tokens), the shell snapshots (the environment of
/// the user's shell), debug logs, the file and paste histories, the owner's
/// dev mods and admin seed, and the sessions' own transcripts (with their
/// peer copies, `<session>.jsonl.rebuilt-pending`), subagent transcripts
/// and tool results (whatever a session ever printed). A
/// project's `memory/` and `workflows/` are not among them.
pub const CLAUDE_DIR_SENSITIVE: &[&str] = &[
    "settings*",
    ".credentials*",
    "**/*credential*",
    ".claude.json*",
    "backups/**",
    "sessions/**",
    "session-env/**",
    "ssh/**",
    "history.jsonl*",
    "mcp-needs-auth-cache.json*",
    "ide/**",
    "shell-snapshots/**",
    "debug/**",
    "file-history/**",
    "paste-cache/**",
    "dev-mods/**",
    "seed-admin/**",
    "projects/*/*.jsonl*",
    "projects/*/*/subagents/**",
    "projects/*/*/tool-results/**",
    "**/*.key",
    "**/*.pem",
    "**/*.env*",
];

/// Deny rules for a Claude Code directory `dir` other than `~/.claude`
/// (`CLAUDE_CONFIG_DIR`, which `spawn loop` takes only as an absolute
/// path): its sensitive files ([`CLAUDE_DIR_SENSITIVE`]) to the Read and
/// Edit tools when `dir` is absolute, and every Bash command that names
/// it, fail-closed as `.claude`'s: `dir` itself, and its last component
/// after a `/`, before one, or after `cd ` (`~/.claude-fleet/…`,
/// `$HOME//.claude-fleet`, `cd .claude-fleet`). `Bash(*CLAUDE_CONFIG_DIR*)`
/// refuses a command whose text names the variable (`cat
/// $CLAUDE_CONFIG_DIR/…`); like every Bash rule it matches the command's
/// text, not what the shell expands. A short last component refuses more
/// than the directory: a name of its own (`.claude-fleet`) is the one to
/// choose.
pub fn claude_dir_deny(dir: &str) -> Vec<String> {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() {
        return Vec::new();
    }
    let mut rules = if dir.starts_with('/') {
        claude_dir_rules(&format!("/{dir}"))
    } else {
        Vec::new()
    };
    rules.push(format!("Bash(*{dir}*)"));
    let base = dir.rsplit('/').next().unwrap_or_default();
    if !base.is_empty() && base != dir {
        rules.push(format!("Bash(*/{base}*)"));
        rules.push(format!("Bash(*{base}/*)"));
        rules.push(format!("Bash(*cd {base}*)"));
    }
    rules.push("Bash(*CLAUDE_CONFIG_DIR*)".to_string());
    rules
}

/// The Read and Edit rules of a Claude Code directory, `path` as the rules
/// name it (`~/.claude`, `//data/fleet-claude`).
pub fn claude_dir_rules(path: &str) -> Vec<String> {
    ["Read", "Edit"]
        .iter()
        .flat_map(|tool| {
            CLAUDE_DIR_SENSITIVE
                .iter()
                .map(move |below| format!("{tool}({path}/{below})"))
        })
        .collect()
}

/// Settings passed to Claude Code for an engine on `profile`, through
/// `relay` when there is one.
///
/// `--settings` takes inline JSON, which Claude Code merges over the user's
/// settings files: a key set here wins, and `env` merges name by name
/// (checked with Claude Code 2.1.318: an inline `env` naming only the base
/// URL and the haiku slot kept the user's main model and auth token). So
/// the gateway's token reaches the engine from the user's own settings, as
/// it would without Spawn, and Spawn never holds it.
///
/// The permission keys are repeated so the engine never depends on the
/// user's file for them: without them it stops on a startup dialog and
/// never reads the prompt the Bridge types into the pane. No hooks: the
/// Bridge reads what the engine does from its transcript and its screen.
///
/// With a relay, the engine calls it instead of the gateway, and the haiku
/// slot (Claude Code's small model for background work, also
/// `ANTHROPIC_SMALL_FAST_MODEL`) is the relay's small model. The cheap
/// profile pins every slot (issue #79): the top-level `model`, the main,
/// sonnet, opus and subagent slots to its main model, so neither a model
/// the user's own settings name nor a subagent's leaves the cheap
/// provider. The default profile names every env slot too
/// ([`MODEL_SLOTS`]): the models the relay names
/// ([`ModelRelay::default_model`] and the per-slot overrides), and an
/// empty value for each slot it does not name. Claude Code reads an empty
/// slot as unset (read in Claude Code 2.1.322: the main model is
/// `ANTHROPIC_MODEL || settings.model || built-in`, and an empty
/// `CLAUDE_CODE_SUBAGENT_MODEL` inherits the main one), so no slot takes a
/// value from the env of `~/.claude/settings.json` (issue #79: a host file
/// rewritten to a raw provider model took the fleet down). The top-level
/// `model` is always pinned as well (to `""` when `SPAWN_DEFAULT_MODEL` is
/// unset), so a `model` key in host settings cannot name the default
/// profile's main model; managed `CLAUDE_CONFIG_DIR` isolation also keeps
/// `~/.claude/settings.json` out by default unless explicitly inherited.
/// Without a relay nothing about models is set: the
/// cheap profile needs one, and the Bridge refuses to
/// start it without.
///
/// No credential is ever set here: `ANTHROPIC_AUTH_TOKEN` stays the one
/// the user's settings give (the relay forwards it to the gateway and
/// holds none itself).
///
/// Every engine is denied the host's credential files and the programs
/// that read them ([`CREDENTIAL_DENY`]): a fleet worker read the loop's
/// environment file once (2026-11-08). Every engine also refuses
/// cross-session peer messages ([`CROSS_SESSION_INBOUND`]).
pub fn claude_settings(relay: Option<&ModelRelay>, profile: ModelProfile) -> String {
    claude_settings_in(relay, profile, None)
}

/// Every model slot [`claude_settings`] names whenever an engine goes
/// through a relay (issue #79), whatever its profile: a slot left out of
/// the inline `env` is a slot `~/.claude/settings.json` decides.
pub const MODEL_SLOTS: [&str; 6] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
];

/// [`claude_settings`] for an engine whose Claude Code directory is
/// `config_dir` (`CLAUDE_CONFIG_DIR`, issue #79) rather than `~/.claude`:
/// its sensitive files are denied as `~/.claude`'s are
/// ([`claude_dir_deny`]), on top of [`CREDENTIAL_DENY`].
pub fn claude_settings_in(
    relay: Option<&ModelRelay>,
    profile: ModelProfile,
    config_dir: Option<&str>,
) -> String {
    let mut settings = base_settings(config_dir);
    if let Some(relay) = relay {
        let mut env = serde_json::Map::new();
        // Every slot is named (issue #79): one the relay does not name is
        // pinned empty, which Claude Code reads as unset, so the host's
        // `~/.claude/settings.json` cannot fill it.
        let mut pin = |slot: &str, model: Option<&str>| {
            env.insert(slot.to_string(), json!(model.unwrap_or_default()));
        };
        pin("ANTHROPIC_BASE_URL", Some(&relay.url));
        let main = relay.main_model(profile);
        let (sonnet, opus, subagent) = match profile {
            ModelProfile::Cheap => (main, main, main),
            ModelProfile::Default => (
                relay.sonnet_model.as_deref().or(main),
                relay.opus_model.as_deref().or(main),
                relay.subagent_model.as_deref().or(main),
            ),
        };
        pin("ANTHROPIC_MODEL", main);
        pin("ANTHROPIC_DEFAULT_OPUS_MODEL", opus);
        pin("ANTHROPIC_DEFAULT_SONNET_MODEL", sonnet);
        pin("CLAUDE_CODE_SUBAGENT_MODEL", subagent);
        pin("ANTHROPIC_DEFAULT_HAIKU_MODEL", Some(&relay.small_model));
        pin("ANTHROPIC_SMALL_FAST_MODEL", Some(&relay.small_model));
        settings["env"] = serde_json::Value::Object(env);
        settings["model"] = json!(main.unwrap_or_default());
    }
    settings.to_string()
}

/// What every engine running Claude Code is handed whatever its models:
/// permissions bypassed with the host's credentials denied
/// ([`CREDENTIAL_DENY`], and `config_dir`'s secrets by
/// [`claude_dir_deny`]), no startup permission prompt, and cross-session
/// peer messages refused ([`CROSS_SESSION_INBOUND`]).
fn base_settings(config_dir: Option<&str>) -> serde_json::Value {
    let mut deny: Vec<String> = CREDENTIAL_DENY
        .iter()
        .map(|rule| (*rule).to_string())
        .collect();
    if let Some(dir) = config_dir {
        deny.extend(claude_dir_deny(dir));
    }
    json!({
        "permissions": {
            "defaultMode": "bypassPermissions",
            "deny": deny,
        },
        "skipDangerousModePermissionPrompt": true,
        "crossSessionInbound": CROSS_SESSION_INBOUND,
    })
}

/// Settings for Claude Code running one named `model` in every slot (the
/// `ccr` engine, [`crate::driver::CcrDriver`]): the base every engine gets
/// ([`claude_settings_in`]'s permissions, deny rules and peer refusal),
/// the top-level `model` and the main, opus, sonnet and subagent slots
/// pinned to `model`, and the haiku slot (`ANTHROPIC_DEFAULT_HAIKU_MODEL`,
/// `ANTHROPIC_SMALL_FAST_MODEL`) to `small_model`, else `model`. Every
/// slot of [`MODEL_SLOTS`] is named, so neither the user's settings nor a
/// subagent picks another model.
///
/// Through `relay`, `ANTHROPIC_BASE_URL` is the relay's URL, which sends
/// the model's requests to its provider with the provider's key: no key
/// or token is ever written here. Without a relay the base URL is left to
/// the user's settings (the Bridge starts no `ccr` engine without one).
pub fn claude_settings_for_model(
    relay: Option<&ModelRelay>,
    config_dir: Option<&str>,
    model: &str,
    small_model: Option<&str>,
) -> String {
    let mut settings = base_settings(config_dir);
    let small = small_model.unwrap_or(model);
    let mut env = serde_json::Map::new();
    if let Some(relay) = relay {
        env.insert("ANTHROPIC_BASE_URL".to_string(), json!(relay.url));
    }
    for slot in MODEL_SLOTS {
        let pinned = match slot {
            "ANTHROPIC_DEFAULT_HAIKU_MODEL" | "ANTHROPIC_SMALL_FAST_MODEL" => small,
            _ => model,
        };
        env.insert(slot.to_string(), json!(pinned));
    }
    settings["env"] = serde_json::Value::Object(env);
    settings["model"] = json!(model);
    settings.to_string()
}

/// What every engine does with a cross-session peer message (objective
/// 206, issue #42): Claude Code's `crossSessionInbound`, "refuse". Every
/// Claude Code session of this user lists the others from the shared
/// `~/.claude/sessions` records and can `SendMessage` into one; the engines
/// skip permission prompts, so under Claude Code's default (mode parity) a
/// message from another bypassing session would be delivered with no one
/// approving it. Refused, its sender gets a "refused" receipt. The inline
/// `--settings` value wins over the user's own file (only managed settings
/// override it); a Claude Code without the setting ignores the key. Spawn's
/// own input, typed into the engine's pane, is no peer message and is
/// unchanged. Claude Code enforces it; Spawn only hands it over.
pub const CROSS_SESSION_INBOUND: &str = "refuse";

/// Claude arguments for `session`: unnamed, a new one with that id
/// (`--session-id`), or the earlier one resumed (`--resume`), with
/// `settings` from [`claude_settings`]. The prompt is typed into the pane,
/// never passed here.
pub fn claude_arguments(session: NativeSession<'_>, settings: &str) -> Vec<String> {
    // The engine runs in a container with no credentials of its own, so the
    // permission prompts have nowhere to go. The sandbox is the boundary.
    let mut arguments = vec![
        "--ax-screen-reader".to_string(),
        "--allow-dangerously-skip-permissions".to_string(),
        "--settings".to_string(),
        settings.to_string(),
    ];
    match session {
        NativeSession::Unnamed => {}
        NativeSession::New(id) => arguments.extend(["--session-id".to_string(), id.to_string()]),
        NativeSession::Resume(id) => arguments.extend(["--resume".to_string(), id.to_string()]),
    }
    arguments
}

/// The id of the Claude session a new execution starts: a UUID derived from
/// the execution, so the Bridge knows the transcript before the engine runs.
pub fn claude_session_id(execution: &ExecutionId) -> String {
    let hash = |seed: u64| {
        execution.as_str().bytes().fold(seed, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
    };
    let (high, low) = (hash(0xcbf2_9ce4_8422_2325), hash(0x8422_2325_cbf2_9ce4));
    // Version 4 and the RFC 4122 variant, so the engine accepts it.
    let high = (high & !0xf000) | 0x4000;
    let low = (low & !(0b11 << 62)) | (0b10 << 62);
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        high >> 32,
        (high >> 16) & 0xffff,
        high & 0xffff,
        low >> 48,
        low & 0xffff_ffff_ffff
    )
}
