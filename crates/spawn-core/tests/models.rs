//! Engine model profiles: the settings each profile gives Claude Code, and
//! how the Bridge picks, records and keeps a session's profile.

mod common;

use std::collections::BTreeSet;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{drive_ticks, events, start_action, store_with_clock_at, submit_for};
use serde_json::{Map, Value, json};
use spawn_core::bridge::{
    Bridge, BridgeConfig, CLAUDE_DIR_SENSITIVE, CREDENTIAL_DENY, CROSS_SESSION_INBOUND,
    LaunchEnvironment, MODEL_SLOTS, ModelRelay, TickReport, claude_dir_deny, claude_dir_rules,
    claude_settings,
};
use spawn_core::command::CommandAction;
use spawn_core::event::{EventKind, LaunchSummary, ModelProfile};
use spawn_core::id::CommandId;
use spawn_core::memory::MemoryStore;
use spawn_core::port::Launch;

fn relay(url: &str) -> ModelRelay {
    ModelRelay {
        url: url.to_string(),
        cheap_model: "deepseek-v4-pro".to_string(),
        small_model: "deepseek-flash".to_string(),
        ..ModelRelay::default()
    }
}

fn configured_relay(url: &str) -> ModelRelay {
    ModelRelay {
        default_model: Some("claude-opus-5-5".to_string()),
        sonnet_model: Some("claude-sonnet-5-5".to_string()),
        subagent_model: Some("claude-haiku-5-5".to_string()),
        ..relay(url)
    }
}

fn parse_json(s: &str) -> Value {
    serde_json::from_str(s).expect("settings are JSON")
}

fn top_level_model(settings: &str) -> Option<String> {
    parse_json(settings)
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn env(settings: &str) -> Option<Map<String, Value>> {
    parse_json(settings)
        .get("env")
        .and_then(Value::as_object)
        .cloned()
}

fn assert_no_secrets(env: &Map<String, Value>) {
    assert!(
        env.keys()
            .all(|name| !name.contains("TOKEN") && !name.contains("KEY"))
    );
}

fn listening() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    (listener, url)
}

fn closed() -> String {
    let (listener, url) = listening();
    drop(listener);
    url
}

fn assert_no_relay_env(settings: &str) {
    let parsed = parse_json(settings);
    assert_eq!(parsed["promptSuggestionEnabled"], false);
    let env = env(settings).expect("non-relay settings still disable prompt suggestions in env");
    assert_eq!(env.len(), 1, "{env:?}");
    assert_eq!(env["CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION"], "false");
}

fn assert_profile_slots(settings: &str, top: &str, slots: [&str; 4]) {
    assert_eq!(
        top_level_model(settings).as_deref(),
        Some(top),
        "{settings}"
    );
    assert_eq!(parse_json(settings)["promptSuggestionEnabled"], false);
    let env = env(settings).expect("an env");
    let expected = [
        ("ANTHROPIC_BASE_URL", "http://127.0.0.1:8791"),
        ("ANTHROPIC_MODEL", slots[0]),
        ("ANTHROPIC_DEFAULT_OPUS_MODEL", slots[1]),
        ("ANTHROPIC_DEFAULT_SONNET_MODEL", slots[2]),
        ("CLAUDE_CODE_SUBAGENT_MODEL", slots[3]),
        ("ANTHROPIC_DEFAULT_HAIKU_MODEL", "deepseek-flash"),
        ("ANTHROPIC_SMALL_FAST_MODEL", "deepseek-flash"),
        ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "false"),
    ];
    assert_eq!(env.len(), expected.len(), "{env:?}");
    for (k, v) in expected {
        assert_eq!(env[k], v, "{k}");
    }
    assert_no_secrets(&env);
}

#[test]
fn claude_settings_slots_pinning_profiles_and_launch_summary_wire_contract() {
    for profile in [ModelProfile::Default, ModelProfile::Cheap] {
        let s = claude_settings(None, profile);
        assert_no_relay_env(&s);
        assert!(s.contains("skipDangerousModePermissionPrompt"));
    }

    let url = "http://127.0.0.1:8791";
    let basic = relay(url);
    let conf = configured_relay(url);
    let opus_only = ModelRelay {
        default_model: None,
        opus_model: Some("claude-opus-5-5".to_string()),
        ..configured_relay(url)
    };
    assert_profile_slots(
        &claude_settings(Some(&basic), ModelProfile::Default),
        "",
        [""; 4],
    );
    assert_profile_slots(
        &claude_settings(Some(&basic), ModelProfile::Cheap),
        "deepseek-v4-pro",
        ["deepseek-v4-pro"; 4],
    );
    assert_profile_slots(
        &claude_settings(Some(&conf), ModelProfile::Default),
        "claude-opus-5-5",
        [
            "claude-opus-5-5",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
        ],
    );
    assert_profile_slots(
        &claude_settings(Some(&opus_only), ModelProfile::Default),
        "",
        [
            "",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
        ],
    );
    let cheap = claude_settings(Some(&conf), ModelProfile::Cheap);
    assert_eq!(top_level_model(&cheap).as_deref(), Some("deepseek-v4-pro"));
    assert!(!cheap.contains("claude-opus-5-5"));

    let mut ambient: Map<String, Value> = MODEL_SLOTS
        .iter()
        .map(|s| ((*s).to_string(), json!("kimi-k3-1-pro-261024")))
        .collect();
    ambient.insert(
        "ANTHROPIC_BASE_URL".into(),
        json!("https://ark.cn-beijing.volces.com/api/compatible"),
    );
    for r in [&basic, &conf, &opus_only] {
        for profile in [ModelProfile::Default, ModelProfile::Cheap] {
            let settings = claude_settings(Some(r), profile);
            let pinned = env(&settings).expect("env");
            assert!(MODEL_SLOTS.iter().all(|s| pinned.contains_key(*s)));
            assert_eq!(
                top_level_model(&settings).as_deref(),
                Some(r.main_model(profile).unwrap_or(""))
            );
            let mut merged_top = json!({ "model": "kimi-k3-1-pro-261024" });
            for (k, v) in parse_json(&settings).as_object().into_iter().flatten() {
                merged_top[k] = v.clone();
            }
            assert_ne!(
                merged_top.get("model").and_then(Value::as_str),
                Some("kimi-k3-1-pro-261024")
            );
            let mut merged = ambient.clone();
            merged.extend(pinned.clone());
            assert_eq!(merged["ANTHROPIC_BASE_URL"], url);
            assert!(
                MODEL_SLOTS
                    .iter()
                    .all(|s| merged[*s] != "kimi-k3-1-pro-261024")
            );
            assert_no_secrets(&pinned);
        }
    }
}

#[test]
fn model_profile_and_relay_origin_contracts() {
    assert_eq!(
        (
            ModelProfile::parse("cheap"),
            ModelProfile::parse("default"),
            ModelProfile::parse("opus")
        ),
        (Some(ModelProfile::Cheap), Some(ModelProfile::Default), None)
    );
    let plain = serde_json::to_value(start_action("p", None, None)).unwrap();
    assert!(plain.get("model").is_none());
    let cheap_cmd =
        serde_json::to_value(start_action("p", None, Some(ModelProfile::Cheap))).unwrap();
    assert_eq!(cheap_cmd["model"], "cheap");
    assert_eq!(
        serde_json::from_value::<CommandAction>(cheap_cmd).unwrap(),
        start_action("p", None, Some(ModelProfile::Cheap))
    );
    assert_eq!(
        serde_json::from_str::<CommandAction>(r#"{"type":"resume","prompt":"go on"}"#).unwrap(),
        CommandAction::Resume {
            prompt: Some("go on".into()),
            model: None
        }
    );

    for (u, origin) in [
        ("http://127.0.0.1:8791", "http://127.0.0.1:8791"),
        ("http://127.0.0.1:8791/", "http://127.0.0.1:8791"),
        ("http://localhost", "http://localhost"),
        (
            "https://relay.example:8443/v1?q=1#x",
            "https://relay.example:8443",
        ),
        ("http://[::1]:8791/p", "http://[::1]:8791"),
        ("http://[fe80::1]", "http://[fe80::1]"),
    ] {
        assert_eq!(LaunchSummary::relay_origin(u).as_deref(), Some(origin));
    }
    for bad in [
        "http://user:[redacted]@host:1",
        "http://user:s3cret@host:1",
        "http://u:se?cret@h",
        "http://u:se#cret@h",
        "http://u:se/cret@h",
        "http://tok@[::1]:8791/p",
        "http://a@b@host:1",
        "http://host:",
        "http://host:80:81",
        "http://host:8o",
        "http://[::1",
        "http://[::1]x",
        "http://ho_st:1",
        "127.0.0.1:8791",
        "http://",
    ] {
        assert_eq!(LaunchSummary::relay_origin(bad), None, "{bad}");
    }
}

#[test]
fn execution_started_launch_summary_wire_contract() {
    let url = "http://127.0.0.1:8791";
    let old = r#"{"name":"execution.started","detail":{"engine":"claude","workspace":"1:/workspaces/1","command_id":7}}"#;
    let kind: EventKind = serde_json::from_str(old).unwrap();
    let EventKind::ExecutionStarted {
        engine,
        workspace,
        command_id,
        fork,
        model,
        transcript_from,
        launch,
    } = kind.clone()
    else {
        panic!("{kind:?}");
    };
    assert_eq!((launch, model), (None, ModelProfile::Default));
    assert!(
        serde_json::to_value(&kind).unwrap()["detail"]
            .get("launch")
            .is_none()
    );
    let summary = LaunchSummary {
        relay_url: Some(url.to_string()),
        small_model: Some("deepseek-flash".to_string()),
        ..LaunchSummary::default()
    };
    let new = EventKind::ExecutionStarted {
        engine,
        workspace,
        command_id,
        fork,
        model,
        transcript_from,
        launch: Some(summary.clone()),
    };
    let written = serde_json::to_value(&new).unwrap();
    assert_eq!(
        written["detail"]["launch"],
        json!({"relay_url": url, "small_model": "deepseek-flash"})
    );
    assert_eq!(serde_json::from_value::<EventKind>(written).unwrap(), new);
    assert!(LaunchSummary::default().is_empty() && !summary.is_empty());
}

struct Fleet {
    store: Arc<MemoryStore>,
    bridge: Bridge,
    commands: u64,
}

impl Fleet {
    fn new(model_relay: Option<ModelRelay>) -> Self {
        Self::configured(|config| config.model_relay = model_relay)
    }

    fn configured(configure: impl FnOnce(&mut BridgeConfig)) -> Self {
        let (store, _) = store_with_clock_at(1_000, 6);
        let mut config = BridgeConfig::new("tester");
        config.ready_interval = Duration::from_millis(1);
        configure(&mut config);
        let bridge = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
            config,
        );
        Self {
            store,
            bridge,
            commands: 0,
        }
    }

    fn send(&mut self, action: CommandAction) -> TickReport {
        self.commands += 1;
        submit_for(
            &self.store,
            "tester",
            "agent_worker_docs_1",
            "session_worker_docs_1",
            &format!("key_{}", self.commands),
            action,
        );
        let id = CommandId(self.commands);
        drive_ticks(&mut self.bridge, &self.store, |_, s| {
            events(s).into_iter().any(|e| {
                matches!(e.kind, EventKind::CommandFinished { command_id, .. } if command_id == id)
            })
        })
        .expect("tick succeeds")
    }

    fn start(&mut self, model: Option<ModelProfile>) -> TickReport {
        self.send(start_action("write the docs", None, model))
    }

    fn resume(&mut self, model: Option<ModelProfile>) -> TickReport {
        self.send(CommandAction::Resume {
            prompt: Some("go on".to_string()),
            model,
        })
    }

    fn started(&self) -> Vec<ModelProfile> {
        events(&self.store)
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::ExecutionStarted { model, .. } => Some(model),
                _ => None,
            })
            .collect()
    }

    fn failure(&self) -> Option<String> {
        events(&self.store)
            .into_iter()
            .rev()
            .find_map(|e| match e.kind {
                EventKind::CommandFinished { error, .. } => Some(error),
                _ => None,
            })?
    }

    fn settings(launch: &Launch) -> String {
        let at = launch
            .arguments
            .iter()
            .position(|a| a == "--settings")
            .expect("--settings");
        launch.arguments[at + 1].clone()
    }

    fn main_models(&self) -> Vec<Option<String>> {
        self.store
            .launches()
            .iter()
            .map(|launch| {
                env(&Self::settings(launch)).and_then(|e| {
                    e.get("ANTHROPIC_MODEL")
                        .and_then(Value::as_str)
                        .filter(|m| !m.is_empty())
                        .map(str::to_string)
                })
            })
            .collect()
    }
}

fn collect_four_launches(up: &str) -> (Vec<Launch>, Vec<Launch>) {
    let mut fleet = Fleet::new(Some(relay(up)));
    fleet.start(Some(ModelProfile::Cheap));
    fleet.send(CommandAction::Stop {});
    fleet.resume(Some(ModelProfile::Default));
    let through_relay = fleet.store.launches();
    let mut all = through_relay.clone();
    for relay in [None, Some(relay(&closed()))] {
        let mut fleet = Fleet::new(relay);
        fleet.start(None);
        assert!(fleet.failure().is_none(), "{:?}", fleet.failure());
        all.extend(fleet.store.launches());
    }
    assert_eq!(all.len(), 4);
    (through_relay, all)
}

#[test]
fn bridge_relay_fallback_profile_stickiness_and_recorded_launches_contract() {
    for r in [None, Some(relay(&closed()))] {
        let mut fleet = Fleet::new(r);
        fleet.start(Some(ModelProfile::Cheap));
        assert!(fleet.failure().unwrap().contains("model relay"));
        assert!(fleet.started().is_empty() && fleet.store.launches().is_empty());
    }

    let down = closed();
    let mut fb = Fleet::new(Some(relay(&down)));
    let report = fb.start(None);
    assert!(fb.failure().is_none() && fb.started() == [ModelProfile::Default]);
    assert_no_relay_env(&Fleet::settings(&fb.store.launches()[0]));
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains(&down) && w.contains("unreachable"))
    );

    let (_listener, up) = listening();
    let mut fleet = Fleet::new(Some(relay(&up)));
    fleet.start(Some(ModelProfile::Cheap));
    assert!(fleet.failure().is_none());
    fleet.send(CommandAction::Stop {});
    fleet.resume(None);
    assert!(fleet.failure().is_none());
    fleet.send(CommandAction::Stop {});
    fleet.resume(Some(ModelProfile::Default));
    assert!(fleet.failure().is_none());
    assert_eq!(
        fleet.started(),
        [
            ModelProfile::Cheap,
            ModelProfile::Cheap,
            ModelProfile::Default
        ]
    );
    let cheap = Some("deepseek-v4-pro".to_string());
    assert_eq!(fleet.main_models(), [cheap.clone(), cheap, None]);
    assert_eq!(
        env(&Fleet::settings(&fleet.store.launches()[2])).unwrap()["ANTHROPIC_DEFAULT_HAIKU_MODEL"],
        "deepseek-flash"
    );

    let mut fresh = Fleet::new(Some(relay(&up)));
    fresh.start(None);
    assert_eq!(
        (fresh.started(), fresh.main_models()),
        (vec![ModelProfile::Default], vec![None])
    );

    let mut conf_fleet = Fleet::new(Some(configured_relay(&up)));
    conf_fleet.start(Some(ModelProfile::Cheap));
    conf_fleet.send(CommandAction::Stop {});
    conf_fleet.resume(Some(ModelProfile::Default));
    assert!(conf_fleet.failure().is_none());
    let summary = |model: Option<&str>| {
        Some(LaunchSummary {
            relay_url: Some(up.clone()),
            model: model.map(str::to_string),
            small_model: Some("deepseek-flash".to_string()),
            config_dir: None,
        })
    };
    assert_eq!(
        recorded_launches(&conf_fleet),
        [
            summary(Some("deepseek-v4-pro")),
            summary(Some("claude-opus-5-5"))
        ]
    );
    assert_eq!(recorded_launches(&fresh), [summary(None)]);

    for r in [None, Some(configured_relay(&closed()))] {
        let mut own = Fleet::new(r);
        own.start(None);
        let settings = Fleet::settings(&own.store.launches()[0]);
        assert!(own.failure().is_none() && recorded_launches(&own) == [None]);
        assert_no_relay_env(&settings);
        assert!(top_level_model(&settings).is_none());
    }
}

fn denied(launch: &Launch) -> Vec<String> {
    let value = parse_json(&Fleet::settings(launch));
    assert_eq!(value["permissions"]["defaultMode"], "bypassPermissions");
    value["permissions"]["deny"]
        .as_array()
        .expect("a deny list")
        .iter()
        .map(|r| r.as_str().expect("a rule").to_string())
        .collect()
}

#[test]
fn every_launch_refuses_cross_session_and_denies_credentials() {
    assert_eq!(CROSS_SESSION_INBOUND, "refuse");
    let (_listener, up) = listening();
    let (through_relay, launches) = collect_four_launches(&up);
    for launch in &launches {
        let settings = Fleet::settings(launch);
        let value = parse_json(&settings);
        assert_eq!(
            (
                value["crossSessionInbound"].as_str(),
                value["skipDangerousModePermissionPrompt"].as_bool(),
                value["promptSuggestionEnabled"].as_bool(),
                value["env"]["CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION"].as_str(),
            ),
            (Some("refuse"), Some(true), Some(false), Some("false"))
        );
        assert_eq!(denied(launch), CREDENTIAL_DENY);
    }
    let cheap = env(&Fleet::settings(&through_relay[0])).unwrap();
    assert_eq!(
        (&cheap["ANTHROPIC_BASE_URL"], &cheap["ANTHROPIC_MODEL"]),
        (&json!(up.as_str()), &json!("deepseek-v4-pro"))
    );
    let default = env(&Fleet::settings(&through_relay[1])).unwrap();
    assert_eq!(
        (
            &default["ANTHROPIC_DEFAULT_HAIKU_MODEL"],
            &default["ANTHROPIC_MODEL"]
        ),
        (&json!("deepseek-flash"), &json!(""))
    );
    for launch in &launches[2..] {
        assert_no_relay_env(&Fleet::settings(launch));
    }
    let rules = denied(&launches[0]);
    for expected in [
        "Read(~/.local/share/spawn-rsi/*.env*)",
        "Bash(*spawn.env*)",
        "Read(~/.local/share/spawn-rsi/env.sh)",
        "Bash(*spawn-rsi/env.sh*)",
        "Read(~/.config/spawn/**)",
        "Bash(*.config/spawn*)",
        "Edit(~/.config/spawn/**)",
        "Bash(*test-database.url*)",
        "Read(~/.hermes/**)",
        "Bash(*.hermes*)",
        "Read(~/.claude/settings*)",
        "Bash(*.claude/*)",
        "Edit(~/.claude/settings*)",
        "Bash(*/.claude*)",
        "Read(~/.claude/**/*credential*)",
        "Bash(*cd .claude*)",
        "Read(~/.claude/sessions/**)",
        "Read(~/.claude.json*)",
        "Bash(*.claude.json*)",
        "Edit(~/.claude.json*)",
        "Read(~/.ssh/**)",
        "Bash(*/.ssh*)",
        "Read(~/.gnupg/**)",
        "Bash(*.gnupg*)",
        "Bash(*r2.env*)",
        "Read(//data/tmp/ccd-pg/**)",
        "Bash(*/data/tmp/ccd*)",
        "Read(//var/tmp/spawn/**/*.sh)",
        "Bash(*livepsql*)",
        "Read(~/.local/share/spawn-rsi/fleet-pg/**)",
        "Bash(*fleet-pg*)",
        "Read(//run/keep/**)",
        "Read(//run/keep-test/**)",
        "Edit(//run/keep/**)",
        "Edit(//run/keep-test/**)",
        "Bash(*run/keep*)",
        "Bash(*typesafe.api-key*)",
        "Bash(*ccd-db.url*)",
        "Bash(*ccd-db.pw*)",
        "Bash(*/hold.sh*)",
        "Bash(*/deploy.sh*)",
        "Bash(*test-deploy.sh*)",
        "Bash(*cutover-controller*)",
        "Bash(*pg-backup*)",
        "Bash(*pg-restore-drill*)",
        "Bash(*backup/lib.sh*)",
        "Bash(*/var/tmp/spawn/*.sh*)",
        "Bash(*/environ*)",
        "Bash(pkill:*)",
        "Bash(killall:*)",
        "Bash(*pkill *)",
        "Bash(*killall *)",
        "Bash(*kill *$(pgrep*)",
        "Bash(*pgrep *|*kill*)",
        "Bash(*kill -1)",
        "Bash(*kill -1 *)",
        "Bash(*kill -- -1)",
        "Bash(*kill -- -1 *)",
        "Bash(*kill * -1)",
        "Bash(*kill * -1 *)",
        "Bash(*xargs kill*)",
        "Bash(*xargs * kill*)",
    ] {
        assert!(rules.iter().any(|r| r == expected), "{expected}");
    }
    assert!(
        !rules
            .iter()
            .any(|r| r == "Bash(kill:*)" || r == "Bash(*kill *)")
    );
    assert!(!rules.iter().any(|r| r.ends_with("/var/tmp/spawn/**)")));
    assert!(
        !rules
            .iter()
            .any(|r| r.contains("spawn-rsi*") || r.contains("/ws"))
    );
}

#[derive(Debug, Default)]
struct Later {
    asked: AtomicUsize,
}

impl LaunchEnvironment for Later {
    fn environment(&self) -> Vec<(String, String)> {
        if self.asked.fetch_add(1, Ordering::SeqCst) == 0 {
            return Vec::new();
        }
        vec![(
            "SPAWN_TEST_DATABASE_URL".to_string(),
            "postgres://fleet@%2Ftmp%2Ffleet/spawn_fleet_test".to_string(),
        )]
    }
}

#[test]
fn the_launch_environment_is_asked_at_every_launch() {
    let later = Arc::new(Later::default());
    let mut fleet = Fleet::configured(|config| {
        config.environment.push((
            "SPAWN_TEST_DATABASE_URL".to_string(),
            "postgres://stale@%2Ftmp%2Fstale/x".to_string(),
        ));
        config.launch_environment = Some(later.clone());
    });
    fleet.start(None);
    fleet.send(CommandAction::Stop {});
    fleet.resume(None);
    let launches = fleet.store.launches();
    assert_eq!(launches.len(), 2);
    assert_eq!(later.asked.load(Ordering::SeqCst), 2);
    let urls = |launch: &Launch| -> Vec<String> {
        launch
            .environment
            .iter()
            .filter(|(n, _)| n == "SPAWN_TEST_DATABASE_URL")
            .map(|(_, v)| v.clone())
            .collect()
    };
    assert_eq!(urls(&launches[0]), ["postgres://stale@%2Ftmp%2Fstale/x"]);
    assert_eq!(
        urls(&launches[1]),
        ["postgres://fleet@%2Ftmp%2Ffleet/spawn_fleet_test"]
    );
    for launch in &launches {
        assert!(!launch.arguments.iter().any(|a| a.contains("postgres://")));
    }
}

#[test]
fn the_kill_rules_catch_one_as_a_whole_argument_only() {
    fn matches(rule: &str, command: &str) -> bool {
        let body = &rule["Bash(".len()..rule.len() - 1];
        if let Some(prefix) = body.strip_suffix(":*") {
            return command.starts_with(prefix);
        }
        let (pattern, text): (Vec<char>, Vec<char>) =
            (body.chars().collect(), command.chars().collect());
        let (n, m) = (pattern.len(), text.len());
        let mut reach = vec![vec![false; m + 1]; n + 1];
        reach[0][0] = true;
        for i in 1..=n {
            if pattern[i - 1] == '*' {
                reach[i][0] = reach[i - 1][0];
            }
            for j in 1..=m {
                reach[i][j] = match pattern[i - 1] {
                    '*' => reach[i - 1][j] || reach[i][j - 1],
                    c => reach[i - 1][j - 1] && c == text[j - 1],
                };
            }
        }
        reach[n][m]
    }
    let rules: Vec<&str> = CREDENTIAL_DENY
        .iter()
        .copied()
        .filter(|r| r.contains("kill"))
        .collect();
    let denied = |cmd: &str| rules.iter().any(|r| matches(r, cmd));
    for cmd in [
        "kill -1",
        "kill -1 1234",
        "kill -- -1",
        "kill -9 1234 -1",
        "kill -s TERM -1",
        "sudo kill -1",
        "ps aux | grep worker | awk '{print $2}' | xargs kill",
        "ps -ef | awk '{print $2}' | xargs -r kill",
    ] {
        assert!(denied(cmd), "{cmd}");
    }
    for cmd in [
        "kill 1234",
        "kill -15 1234",
        "kill -19 1234",
        "kill -TERM 1234",
        "kill -- 1234",
        "kill -9 1234",
    ] {
        assert!(!denied(cmd), "{cmd}");
    }
}

fn recorded_launches(fleet: &Fleet) -> Vec<Option<LaunchSummary>> {
    events(&fleet.store)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ExecutionStarted { launch, .. } => Some(launch),
            _ => None,
        })
        .collect()
}

#[test]
fn claude_config_dir_rules_and_deny_lists_match_contract() {
    let mut fleet = Fleet::configured(|config| {
        config
            .environment
            .push(("CLAUDE_CONFIG_DIR".into(), "/data/fleet-claude".into()));
    });
    fleet.start(None);
    assert!(fleet.failure().is_none());
    let launches = fleet.store.launches();
    assert!(
        launches[0]
            .environment
            .iter()
            .any(|(n, v)| n == "CLAUDE_CONFIG_DIR" && v == "/data/fleet-claude")
    );
    let rules = denied(&launches[0]);
    assert_eq!(&rules[..CREDENTIAL_DENY.len()], CREDENTIAL_DENY);
    let extra = &rules[CREDENTIAL_DENY.len()..];
    assert_eq!(extra, claude_dir_deny("/data/fleet-claude"));
    for rule in [
        "Read(//data/fleet-claude/settings*)",
        "Edit(//data/fleet-claude/settings*)",
        "Read(//data/fleet-claude/**/*credential*)",
        "Read(//data/fleet-claude/sessions/**)",
        "Read(//data/fleet-claude/.claude.json*)",
        "Edit(//data/fleet-claude/.claude.json*)",
        "Bash(*/data/fleet-claude*)",
        "Bash(*/fleet-claude*)",
        "Bash(*fleet-claude/*)",
        "Bash(*cd fleet-claude*)",
        "Bash(*CLAUDE_CONFIG_DIR*)",
    ] {
        assert!(extra.iter().any(|k| k == rule), "{rule}");
    }
    assert_eq!(
        recorded_launches(&fleet),
        [Some(LaunchSummary {
            config_dir: Some("/data/fleet-claude".into()),
            ..LaunchSummary::default()
        })]
    );

    let listed: BTreeSet<&str> = CREDENTIAL_DENY
        .iter()
        .copied()
        .filter(|r| r.starts_with("Read(~/.claude/") || r.starts_with("Edit(~/.claude/"))
        .collect();
    let from_list: BTreeSet<String> = ["Read", "Edit"]
        .iter()
        .flat_map(|t| {
            CLAUDE_DIR_SENSITIVE
                .iter()
                .map(move |b| format!("{t}(~/.claude/{b})"))
        })
        .collect();
    let generated: BTreeSet<String> = claude_dir_rules("~/.claude").into_iter().collect();
    assert_eq!(from_list, generated);
    assert_eq!(listed, generated.iter().map(String::as_str).collect());
    for rule in ["Bash(*.claude/*)", "Bash(*/.claude*)", "Bash(*cd .claude*)"] {
        assert!(CREDENTIAL_DENY.contains(&rule));
    }
}
