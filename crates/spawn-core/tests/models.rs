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

#[test]
fn without_a_relay_the_settings_name_no_models() {
    for profile in [ModelProfile::Default, ModelProfile::Cheap] {
        let settings = claude_settings(None, profile);
        assert!(env(&settings).is_none(), "{settings}");
        assert!(settings.contains("skipDangerousModePermissionPrompt"));
    }
}

fn assert_profile_slots(settings: &str, top: &str, slots: [&str; 4]) {
    assert_eq!(
        top_level_model(settings).as_deref(),
        Some(top),
        "{settings}"
    );
    let env = env(settings).expect("an env");
    let expected = [
        ("ANTHROPIC_BASE_URL", "http://127.0.0.1:8791"),
        ("ANTHROPIC_MODEL", slots[0]),
        ("ANTHROPIC_DEFAULT_OPUS_MODEL", slots[1]),
        ("ANTHROPIC_DEFAULT_SONNET_MODEL", slots[2]),
        ("CLAUDE_CODE_SUBAGENT_MODEL", slots[3]),
        ("ANTHROPIC_DEFAULT_HAIKU_MODEL", "deepseek-flash"),
        ("ANTHROPIC_SMALL_FAST_MODEL", "deepseek-flash"),
    ];
    assert_eq!(env.len(), expected.len(), "{env:?}");
    for (k, v) in expected {
        assert_eq!(env[k], v, "{k}");
    }
    assert_no_secrets(&env);
}

#[test]
fn the_default_profile_moves_only_the_small_model() {
    let settings = claude_settings(Some(&relay("http://127.0.0.1:8791")), ModelProfile::Default);
    assert_profile_slots(&settings, "", ["", "", "", ""]);
}

#[test]
fn the_default_profile_pins_the_slots_the_relay_names() {
    let relay = configured_relay("http://127.0.0.1:8791");
    let settings = claude_settings(Some(&relay), ModelProfile::Default);
    assert_profile_slots(
        &settings,
        "claude-opus-5-5",
        [
            "claude-opus-5-5",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
        ],
    );

    let slots = ModelRelay {
        default_model: None,
        opus_model: Some("claude-opus-5-5".to_string()),
        ..configured_relay("http://127.0.0.1:8791")
    };
    let settings = claude_settings(Some(&slots), ModelProfile::Default);
    assert_profile_slots(
        &settings,
        "",
        [
            "",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
        ],
    );

    let cheap = claude_settings(Some(&relay), ModelProfile::Cheap);
    assert_eq!(top_level_model(&cheap).as_deref(), Some("deepseek-v4-pro"));
    assert!(!cheap.contains("claude-opus-5-5"), "{cheap}");
}

#[test]
fn the_cheap_profile_moves_every_slot() {
    let settings = claude_settings(Some(&relay("http://127.0.0.1:8791")), ModelProfile::Cheap);
    assert_profile_slots(
        &settings,
        "deepseek-v4-pro",
        [
            "deepseek-v4-pro",
            "deepseek-v4-pro",
            "deepseek-v4-pro",
            "deepseek-v4-pro",
        ],
    );
}

#[test]
fn every_model_slot_is_pinned_so_the_host_settings_cannot_drift_them() {
    let mut ambient: Map<String, Value> = MODEL_SLOTS
        .iter()
        .map(|s| ((*s).to_string(), json!("kimi-k3-1-pro-261024")))
        .collect();
    ambient.insert(
        "ANTHROPIC_BASE_URL".into(),
        json!("https://ark.cn-beijing.volces.com/api/compatible"),
    );
    let relays = [
        relay("http://127.0.0.1:8791"),
        configured_relay("http://127.0.0.1:8791"),
        ModelRelay {
            default_model: None,
            opus_model: Some("claude-opus-5-5".to_string()),
            ..configured_relay("http://127.0.0.1:8791")
        },
    ];
    for relay in &relays {
        for profile in [ModelProfile::Default, ModelProfile::Cheap] {
            let settings = claude_settings(Some(relay), profile);
            let pinned = env(&settings).expect("an env");
            for slot in MODEL_SLOTS {
                assert!(pinned.contains_key(slot), "{slot} unpinned: {settings}");
            }
            assert_eq!(
                top_level_model(&settings).as_deref(),
                Some(relay.main_model(profile).unwrap_or(""))
            );
            let mut merged_top = json!({ "model": "kimi-k3-1-pro-261024" });
            if let Some(obj) = parse_json(&settings).as_object() {
                for (k, v) in obj {
                    merged_top[k] = v.clone();
                }
            }
            assert_ne!(
                merged_top.get("model").and_then(Value::as_str),
                Some("kimi-k3-1-pro-261024")
            );
            let mut merged = ambient.clone();
            merged.extend(pinned.clone());
            assert_eq!(merged["ANTHROPIC_BASE_URL"], "http://127.0.0.1:8791");
            for slot in MODEL_SLOTS {
                assert_ne!(merged[slot], "kimi-k3-1-pro-261024", "{slot}: {settings}");
            }
            assert_no_secrets(&pinned);
        }
    }
}

#[test]
fn profiles_round_trip_and_the_default_is_left_out_of_records() {
    assert_eq!(ModelProfile::parse("cheap"), Some(ModelProfile::Cheap));
    assert_eq!(ModelProfile::parse("default"), Some(ModelProfile::Default));
    assert_eq!(ModelProfile::parse("opus"), None);
    let start = |model| start_action("p", None, model);
    let plain = serde_json::to_value(start(None)).expect("serialize");
    assert!(plain.get("model").is_none(), "{plain}");
    let cheap = serde_json::to_value(start(Some(ModelProfile::Cheap))).expect("serialize");
    assert_eq!(cheap["model"], "cheap");
    assert_eq!(
        serde_json::from_value::<CommandAction>(cheap).expect("deserialize"),
        start(Some(ModelProfile::Cheap))
    );
    let resume: CommandAction =
        serde_json::from_str(r#"{"type":"resume","prompt":"go on"}"#).expect("an old resume");
    assert_eq!(
        resume,
        CommandAction::Resume {
            prompt: Some("go on".to_string()),
            model: None
        }
    );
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
fn a_cheap_worker_without_its_relay_fails_visibly_and_starts_nothing() {
    for relay in [None, Some(relay(&closed()))] {
        let mut fleet = Fleet::new(relay);
        fleet.start(Some(ModelProfile::Cheap));
        let failure = fleet.failure().expect("the start failed");
        assert!(failure.contains("model relay"), "{failure}");
        assert!(fleet.started().is_empty());
        assert!(fleet.store.launches().is_empty());
    }
}

#[test]
fn the_default_profile_falls_back_on_claudes_own_settings_when_the_relay_is_down() {
    let url = closed();
    let mut fleet = Fleet::new(Some(relay(&url)));
    let report = fleet.start(None);
    assert!(fleet.failure().is_none());
    assert_eq!(fleet.started(), [ModelProfile::Default]);
    assert!(env(&Fleet::settings(&fleet.store.launches()[0])).is_none());
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains(&url) && w.contains("unreachable")),
        "{:?}",
        report.warnings
    );
}

#[test]
fn a_resumed_cheap_worker_stays_cheap_until_a_command_names_another_profile() {
    let (_listener, url) = listening();
    let mut fleet = Fleet::new(Some(relay(&url)));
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
    let last = env(&Fleet::settings(&fleet.store.launches()[2])).expect("an env");
    assert_eq!(last["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "deepseek-flash");
}

#[test]
fn a_session_that_never_ran_starts_on_the_default_profile() {
    let (_listener, url) = listening();
    let mut fleet = Fleet::new(Some(relay(&url)));
    fleet.start(None);
    assert_eq!(fleet.started(), [ModelProfile::Default]);
    assert_eq!(fleet.main_models(), [None]);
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
fn every_engine_the_bridge_starts_is_denied_the_credential_files() {
    let (_listener, up) = listening();
    let (_, launches) = collect_four_launches(&up);
    for launch in &launches {
        assert_eq!(
            denied(launch),
            CREDENTIAL_DENY,
            "{}",
            Fleet::settings(launch)
        );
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

#[test]
fn every_launch_refuses_cross_session_peer_messages() {
    assert_eq!(CROSS_SESSION_INBOUND, "refuse");
    let (_listener, up) = listening();
    let (through_relay, launches) = collect_four_launches(&up);
    for launch in &launches {
        let settings = Fleet::settings(launch);
        let value = parse_json(&settings);
        assert_eq!(value["crossSessionInbound"], "refuse", "{settings}");
        assert_eq!(
            value["skipDangerousModePermissionPrompt"], true,
            "{settings}"
        );
        assert_eq!(denied(launch), CREDENTIAL_DENY, "{settings}");
    }
    let cheap = env(&Fleet::settings(&through_relay[0])).expect("an env");
    assert_eq!(cheap["ANTHROPIC_BASE_URL"], up.as_str());
    assert_eq!(cheap["ANTHROPIC_MODEL"], "deepseek-v4-pro");
    let default = env(&Fleet::settings(&through_relay[1])).expect("an env");
    assert_eq!(default["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "deepseek-flash");
    assert_eq!(default["ANTHROPIC_MODEL"], "");
    for launch in &launches[2..] {
        assert!(env(&Fleet::settings(launch)).is_none());
    }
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
fn every_start_records_what_its_engine_was_launched_with() {
    let (_listener, up) = listening();
    let mut fleet = Fleet::new(Some(configured_relay(&up)));
    fleet.start(Some(ModelProfile::Cheap));
    fleet.send(CommandAction::Stop {});
    fleet.resume(Some(ModelProfile::Default));
    assert!(fleet.failure().is_none());
    let summary = |model: Option<&str>| {
        Some(LaunchSummary {
            relay_url: Some(up.clone()),
            model: model.map(str::to_string),
            small_model: Some("deepseek-flash".to_string()),
            config_dir: None,
        })
    };
    assert_eq!(
        recorded_launches(&fleet),
        [
            summary(Some("deepseek-v4-pro")),
            summary(Some("claude-opus-5-5"))
        ]
    );

    let mut fleet = Fleet::new(Some(relay(&up)));
    fleet.start(None);
    assert_eq!(recorded_launches(&fleet), [summary(None)]);
}

#[test]
fn a_start_on_claude_s_own_settings_records_no_relay() {
    for relay in [None, Some(configured_relay(&closed()))] {
        let mut fleet = Fleet::new(relay);
        fleet.start(None);
        assert!(fleet.failure().is_none());
        assert_eq!(recorded_launches(&fleet), [None]);
        let settings = Fleet::settings(&fleet.store.launches()[0]);
        assert!(env(&settings).is_none(), "{settings}");
        assert_eq!(top_level_model(&settings), None, "{settings}");
    }
}

#[test]
fn an_engine_on_its_own_claude_directory_is_denied_its_secrets() {
    let mut fleet = Fleet::configured(|config| {
        config.environment.push((
            "CLAUDE_CONFIG_DIR".to_string(),
            "/data/fleet-claude".to_string(),
        ));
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
        assert!(extra.iter().any(|k| k == rule), "{rule}: {extra:?}");
    }
    assert_eq!(
        recorded_launches(&fleet),
        [Some(LaunchSummary {
            config_dir: Some("/data/fleet-claude".to_string()),
            ..LaunchSummary::default()
        })]
    );
}

#[test]
fn the_claude_directory_rules_are_the_credential_rules_for_claude_s_own() {
    let listed: BTreeSet<&str> = CREDENTIAL_DENY
        .iter()
        .copied()
        .filter(|r| r.starts_with("Read(~/.claude/") || r.starts_with("Edit(~/.claude/"))
        .collect();
    let from_list: BTreeSet<String> = ["Read", "Edit"]
        .iter()
        .flat_map(|tool| {
            CLAUDE_DIR_SENSITIVE
                .iter()
                .map(move |b| format!("{tool}(~/.claude/{b})"))
        })
        .collect();
    let generated: BTreeSet<String> = claude_dir_rules("~/.claude").into_iter().collect();
    assert_eq!(from_list, generated);
    assert_eq!(
        listed,
        generated
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>()
    );
    for rule in ["Bash(*.claude/*)", "Bash(*/.claude*)", "Bash(*cd .claude*)"] {
        assert!(CREDENTIAL_DENY.contains(&rule), "{rule}");
    }
}

#[test]
fn a_relay_address_is_recorded_without_credentials() {
    for (url, origin) in [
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
        assert_eq!(
            LaunchSummary::relay_origin(url).as_deref(),
            Some(origin),
            "{url}"
        );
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
fn an_execution_start_without_a_launch_summary_reads_as_before() {
    let old = r#"{"name":"execution.started","detail":{"engine":"claude","workspace":"1:/workspaces/1","command_id":7}}"#;
    let kind: EventKind = serde_json::from_str(old).expect("an old record reads");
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
    assert_eq!(launch, None);
    assert_eq!(model, ModelProfile::Default);
    let written = serde_json::to_value(&kind).expect("serialize");
    assert!(written["detail"].get("launch").is_none(), "{written}");

    let summary = LaunchSummary {
        relay_url: Some("http://127.0.0.1:8791".to_string()),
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
    let written = serde_json::to_value(&new).expect("serialize");
    assert_eq!(
        written["detail"]["launch"],
        json!({"relay_url": "http://127.0.0.1:8791", "small_model": "deepseek-flash"})
    );
    assert_eq!(
        serde_json::from_value::<EventKind>(written).expect("deserialize"),
        new
    );
    assert!(LaunchSummary::default().is_empty());
    assert!(!summary.is_empty());
}
