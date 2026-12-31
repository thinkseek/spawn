//! Claude Code's settings, arguments and session id as the Bridge starts

use serde_json::json;

use super::config::ModelRelay;
use super::deny::CREDENTIAL_DENY;
use crate::driver::NativeSession;
use crate::event::ModelProfile;
use crate::id::ExecutionId;

/// What under a Claude Code directory holds a secret (issue #78), relative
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
pub fn claude_settings(relay: Option<&ModelRelay>, profile: ModelProfile) -> String {
    claude_settings_in(relay, profile, None)
}

/// Every model slot [`claude_settings`] names whenever an engine goes
pub const MODEL_SLOTS: [&str; 6] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
];

/// [`claude_settings`] for an engine whose Claude Code directory is
pub fn claude_settings_in(
    relay: Option<&ModelRelay>,
    profile: ModelProfile,
    config_dir: Option<&str>,
) -> String {
    claude_settings_with_model(relay, profile, config_dir, None)
}

/// [`claude_settings_in`] with an optional explicit model label override (for
/// Claude presets that pin a specific model label instead of the host relay's
/// default/cheap profile).
pub fn claude_settings_with_model(
    relay: Option<&ModelRelay>,
    profile: ModelProfile,
    config_dir: Option<&str>,
    model_label: Option<&str>,
) -> String {
    let mut deny: Vec<String> = CREDENTIAL_DENY
        .iter()
        .map(|rule| (*rule).to_string())
        .collect();
    if let Some(dir) = config_dir {
        deny.extend(claude_dir_deny(dir));
    }
    let mut env = serde_json::Map::new();
    env.insert(
        "CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION".to_string(),
        json!("false"),
    );
    let mut settings = json!({
        "permissions": {
            "defaultMode": "bypassPermissions",
            "deny": deny,
        },
        "skipDangerousModePermissionPrompt": true,
        "promptSuggestionEnabled": false,
        "crossSessionInbound": CROSS_SESSION_INBOUND,
    });
    let explicit = model_label.map(str::trim).filter(|m| !m.is_empty());
    if let Some(relay) = relay {
        let mut pin = |slot: &str, model: Option<&str>| {
            env.insert(slot.to_string(), json!(model.unwrap_or_default()));
        };
        pin("ANTHROPIC_BASE_URL", Some(&relay.url));
        let main = explicit.or_else(|| relay.main_model(profile));
        let (sonnet, opus, subagent) = if explicit.is_some() {
            (main, main, main)
        } else {
            match profile {
                ModelProfile::Cheap => (main, main, main),
                ModelProfile::Default => (
                    relay.sonnet_model.as_deref().or(main),
                    relay.opus_model.as_deref().or(main),
                    relay.subagent_model.as_deref().or(main),
                ),
            }
        };
        pin("ANTHROPIC_MODEL", main);
        pin("ANTHROPIC_DEFAULT_OPUS_MODEL", opus);
        pin("ANTHROPIC_DEFAULT_SONNET_MODEL", sonnet);
        pin("CLAUDE_CODE_SUBAGENT_MODEL", subagent);
        pin("ANTHROPIC_DEFAULT_HAIKU_MODEL", Some(&relay.small_model));
        pin("ANTHROPIC_SMALL_FAST_MODEL", Some(&relay.small_model));
        settings["model"] = json!(main.unwrap_or_default());
    } else if let Some(label) = explicit {
        env.insert("ANTHROPIC_MODEL".to_string(), json!(label));
        settings["model"] = json!(label);
    }
    settings["env"] = serde_json::Value::Object(env);
    settings.to_string()
}

/// What every engine does with a cross-session peer message (objective
pub const CROSS_SESSION_INBOUND: &str = "refuse";

/// Claude arguments for `session`: unnamed, a new one with that id
pub fn claude_arguments(session: NativeSession<'_>, settings: &str) -> Vec<String> {
    let mut arguments = vec![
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
pub fn claude_session_id(execution: &ExecutionId) -> String {
    let hash = |seed| crate::server_error::fnv1a64_from(seed, execution.as_str().as_bytes());
    let (high, low) = (hash(0xcbf2_9ce4_8422_2325), hash(0x8422_2325_cbf2_9ce4));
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

#[cfg(test)]
mod tests {
    use super::{ModelRelay, claude_settings_in, claude_settings_with_model};
    use crate::event::ModelProfile;

    #[test]
    fn claude_settings_always_disables_prompt_suggestions() {
        let relay = ModelRelay {
            url: "http://127.0.0.1:8791".to_string(),
            cheap_model: "deepseek-v4-pro".to_string(),
            small_model: "deepseek-flash".to_string(),
            ..ModelRelay::default()
        };
        for (relay_opt, profile) in [
            (None, ModelProfile::Default),
            (None, ModelProfile::Cheap),
            (Some(&relay), ModelProfile::Default),
            (Some(&relay), ModelProfile::Cheap),
        ] {
            let parsed: serde_json::Value =
                serde_json::from_str(&claude_settings_in(relay_opt, profile, None))
                    .expect("valid settings JSON");
            assert_eq!(parsed["promptSuggestionEnabled"], false);
            assert_eq!(
                parsed["env"]["CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION"],
                "false"
            );
            if relay_opt.is_none() {
                assert_eq!(parsed["env"].as_object().expect("env").len(), 1);
            } else {
                assert_eq!(parsed["env"]["ANTHROPIC_BASE_URL"], relay.url);
            }
        }
        let overridden_with_relay: serde_json::Value =
            serde_json::from_str(&claude_settings_with_model(
                Some(&relay),
                ModelProfile::Default,
                None,
                Some("passthrough/kimi-k3-2-flash-261221"),
            ))
            .expect("valid overridden settings JSON");
        assert_eq!(
            overridden_with_relay["model"],
            "passthrough/kimi-k3-2-flash-261221"
        );
        assert_eq!(
            overridden_with_relay["env"]["ANTHROPIC_MODEL"],
            "passthrough/kimi-k3-2-flash-261221"
        );
        assert_eq!(
            overridden_with_relay["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL"],
            "passthrough/kimi-k3-2-flash-261221"
        );
        assert_eq!(
            overridden_with_relay["env"]["ANTHROPIC_SMALL_FAST_MODEL"],
            relay.small_model
        );
        let overridden_no_relay: serde_json::Value =
            serde_json::from_str(&claude_settings_with_model(
                None,
                ModelProfile::Default,
                None,
                Some("passthrough/kimi-k3-2-flash-261221"),
            ))
            .expect("valid overridden settings JSON without relay");
        assert_eq!(
            overridden_no_relay["model"],
            "passthrough/kimi-k3-2-flash-261221"
        );
        assert_eq!(
            overridden_no_relay["env"]["ANTHROPIC_MODEL"],
            "passthrough/kimi-k3-2-flash-261221"
        );
    }
}
