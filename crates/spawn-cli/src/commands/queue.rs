//! `submit` and `say`: writing commands to the queue with smart resolution.

use std::collections::BTreeSet;
use std::fmt::{Display, Write as _};
use std::sync::atomic::{AtomicU64, Ordering};

use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use spawn_core::command::{CommandAction, Submission};
use spawn_core::id::{AgentId, CommandId, IdempotencyKey, Principal, SessionId};
use spawn_core::port::CommandQueue;

use crate::Flags;
use crate::config::{env_value, open_store};

static AUTO_KEY_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) const USAGE: &str = "usage: spawn submit --agent <agent id> [--session <session id>] [--key <idempotency key>] \
                                --action <command action JSON> [--principal <name>]\n      \
                                (prints command=<id>; omits --session to auto-resolve a single live session,\n       \
                                omits --key to auto-generate one; the principal is spawn unless named;\n       \
                                the actions: start, input, resume, stop, key, as the README lists them)";

pub(crate) const SAY_USAGE: &str = "usage: spawn say <agent> <message> [--session <sid>] [--key <idempotency-key>] [--json]\n      \
                                    (shorthand to submit {\"type\":\"input\",\"text\":\"<message>\"} to <agent>;\n       \
                                    omits --session to auto-resolve a single live session, omits --key to\n       \
                                    auto-generate an idempotency key; accepts optional --principal <name>)";

#[derive(Debug, PartialEq, Eq)]
struct SayArgs {
    agent: AgentId,
    message: String,
    session: Option<SessionId>,
    key: Option<IdempotencyKey>,
    principal: Principal,
    json: bool,
}

pub(crate) fn generate_idempotency_key(prefix: &str) -> Result<IdempotencyKey, String> {
    let ms = crate::verify::now_ms().max(0);
    let mut entropy = [0_u8; 4];
    SystemRandom::new()
        .fill(&mut entropy)
        .map_err(|_| "failed to generate random bytes for idempotency key".to_string())?;
    let mut hex = String::with_capacity(8);
    for b in entropy {
        let _ = write!(hex, "{b:02x}");
    }
    let seq = AUTO_KEY_SEQ.fetch_add(1, Ordering::Relaxed);
    IdempotencyKey::new(format!("{prefix}-{ms}-{}-{seq}-{hex}", std::process::id()))
        .map_err(|e| e.to_string())
}

fn opt_id<T, E: Display>(
    raw: Option<String>,
    parse: fn(String) -> Result<T, E>,
) -> Result<Option<T>, String> {
    raw.map(parse).transpose().map_err(|e| e.to_string())
}

fn resolve_active_session_from_fleet(fleet: &Value, agent: &AgentId) -> Result<SessionId, String> {
    let (mut active, mut inactive) = (BTreeSet::new(), BTreeSet::new());
    for row in fleet.as_array().map_or(&[][..], Vec::as_slice) {
        if row["agent_id"].as_str() != Some(agent.as_str()) {
            continue;
        }
        let Some(sid) = row["session_id"].as_str() else {
            continue;
        };
        if row["live"].as_bool() == Some(true) {
            active.insert(sid.to_string());
        } else {
            inactive.insert(sid.to_string());
        }
    }
    match active.len() {
        1 => {
            SessionId::new(active.into_iter().next().expect("len == 1")).map_err(|e| e.to_string())
        }
        0 if inactive.is_empty() => Err(format!(
            "no active session found for {agent}; pass --session <session_id> explicitly"
        )),
        0 => Err(format!(
            "no active session found for {agent} (inactive sessions: {}); start the agent or pass --session <session_id> explicitly",
            inactive.into_iter().collect::<Vec<_>>().join(", ")
        )),
        count => Err(format!(
            "ambiguous active session for {agent}: found {count} active sessions ({}); pass --session <session_id> to choose one",
            active.into_iter().collect::<Vec<_>>().join(", ")
        )),
    }
}

fn enqueue(
    principal: &Principal,
    agent: AgentId,
    explicit_session: Option<SessionId>,
    explicit_key: Option<IdempotencyKey>,
    key_prefix: &str,
    action: CommandAction,
) -> Result<(CommandId, SessionId, IdempotencyKey), String> {
    let store = open_store()?;
    let session = match explicit_session {
        Some(s) => s,
        None => resolve_active_session_from_fleet(
            &store.fleet_json().map_err(|e| e.to_string())?,
            &agent,
        )?,
    };
    let key = match explicit_key {
        Some(k) => k,
        None => generate_idempotency_key(key_prefix)?,
    };
    let submission = Submission {
        agent_id: agent,
        session_id: session.clone(),
        idempotency_key: key.clone(),
        action,
    };
    let id = if env_value("SPAWN_GATEWAY").is_some() {
        store.submit_via_gateway(&submission)
    } else {
        store.submit(principal, &submission)
    }
    .map_err(|e| e.to_string())?;
    Ok((id, session, key))
}

fn parse_say_args(arguments: &[String]) -> Result<SayArgs, String> {
    let (mut positionals, mut session, mut key, mut principal) = (Vec::new(), None, None, None);
    let (mut json, mut literal_only) = (false, false);
    let mut iter = arguments.iter();
    while let Some(word) = iter.next() {
        if literal_only {
            positionals.push(word.clone());
            continue;
        }
        match word.as_str() {
            "--" => literal_only = true,
            "--json" => json = true,
            flag @ ("--session" | "--key" | "--principal") => {
                let Some(value) = iter.next() else {
                    return Err(format!("{flag} needs a value\n{SAY_USAGE}"));
                };
                if value.starts_with("--") {
                    return Err(format!("{flag} needs a value, found {value}\n{SAY_USAGE}"));
                }
                match flag {
                    "--session" => session = Some(value.clone()),
                    "--key" => key = Some(value.clone()),
                    "--principal" => principal = Some(value.clone()),
                    _ => unreachable!(),
                }
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown flag {other}\n{SAY_USAGE}"));
            }
            positional => positionals.push(positional.to_string()),
        }
    }
    if positionals.len() != 2 {
        return Err(format!(
            "say expects <agent> and <message> (got {} positional arguments)\n{SAY_USAGE}",
            positionals.len()
        ));
    }
    let raw_message = positionals.pop().expect("len == 2");
    let raw_agent = positionals.pop().expect("len == 2");
    if raw_message.trim().is_empty() {
        return Err(format!("message must not be empty\n{SAY_USAGE}"));
    }
    Ok(SayArgs {
        agent: AgentId::new(raw_agent).map_err(|e| e.to_string())?,
        message: raw_message,
        session: opt_id(session, SessionId::new)?,
        key: opt_id(key, IdempotencyKey::new)?,
        principal: Principal::new(principal.unwrap_or_else(|| "human".to_string()))
            .map_err(|e| e.to_string())?,
        json,
    })
}

pub(crate) fn submit(flags: &Flags) -> Result<i32, String> {
    if let Some(name) = flags
        .names()
        .find(|n| !matches!(*n, "agent" | "session" | "key" | "action" | "principal"))
    {
        return Err(format!("unknown flag --{name}\n{USAGE}"));
    }
    let principal = Principal::new(flags.get("principal").unwrap_or_else(|| "spawn".into()))
        .map_err(|e| e.to_string())?;
    let agent = AgentId::new(flags.required("agent")?).map_err(|e| e.to_string())?;
    let session = opt_id(flags.get("session"), SessionId::new)?;
    let key = opt_id(flags.get("key"), IdempotencyKey::new)?;
    let action: CommandAction = serde_json::from_str(&flags.required("action")?)
        .map_err(|e| format!("--action is not a command action: {e}"))?;
    let (id, _, _) = enqueue(&principal, agent, session, key, "submit", action)?;
    println!("command={}", id.0);
    Ok(0)
}

pub(crate) fn say(rest: &[String]) -> Result<i32, String> {
    let args = parse_say_args(rest)?;
    let (id, session, key) = enqueue(
        &args.principal,
        args.agent.clone(),
        args.session,
        args.key,
        "say",
        CommandAction::Input {
            text: args.message,
            tags: Vec::new(),
        },
    )?;
    if args.json {
        let payload = json!({
            "schema_version": 1,
            "command_id": id.0,
            "agent_id": args.agent.as_str(),
            "session_id": session.as_str(),
            "idempotency_key": key.as_str(),
            "principal": args.principal.as_str(),
            "action": "input",
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        println!(
            "command={} agent={} session={} key={}",
            id.0,
            args.agent.as_str(),
            session.as_str(),
            key.as_str()
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use spawn_core::id::{AgentId, Principal, SessionId};

    use super::{
        Flags, generate_idempotency_key, parse_say_args, resolve_active_session_from_fleet, submit,
    };

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn resolve_active_session_succeeds_for_single_live_session() {
        let agent = AgentId::new("agent_supervisor").expect("valid agent");
        let fleet = json!([
            {"agent_id": "agent_supervisor", "session_id": "session_old", "live": false},
            {"agent_id": "agent_supervisor", "session_id": "session_live", "live": true},
            {"agent_id": "agent_other", "session_id": "session_other", "live": true},
        ]);
        let resolved =
            resolve_active_session_from_fleet(&fleet, &agent).expect("single live resolves");
        assert_eq!(resolved, SessionId::new("session_live").expect("valid sid"));
    }

    #[test]
    fn resolve_active_session_rejects_zero_and_lists_inactive_when_present() {
        let agent = AgentId::new("agent_supervisor").expect("valid agent");
        let empty = resolve_active_session_from_fleet(&json!([]), &agent)
            .expect_err("empty fleet must error");
        assert!(empty.contains("no active session found"), "{empty}");
        assert!(empty.contains("--session"), "{empty}");

        let fleet = json!([
            {"agent_id": "agent_supervisor", "session_id": "session_stopped_2", "live": false},
            {"agent_id": "agent_supervisor", "session_id": "session_stopped_1", "live": false},
        ]);
        let err = resolve_active_session_from_fleet(&fleet, &agent)
            .expect_err("only stopped sessions must error");
        assert!(err.contains("no active session found"), "{err}");
        assert!(
            err.contains("session_stopped_1") && err.contains("session_stopped_2"),
            "{err}"
        );
        assert!(err.contains("--session"), "{err}");
    }

    #[test]
    fn resolve_active_session_rejects_ambiguous_and_lists_candidates() {
        let agent = AgentId::new("agent_worker").expect("valid agent");
        let fleet = json!([
            {"agent_id": "agent_worker", "session_id": "session_b", "live": true},
            {"agent_id": "agent_worker", "session_id": "session_a", "live": true},
            {"agent_id": "agent_worker", "session_id": "session_old", "live": false},
        ]);
        let err = resolve_active_session_from_fleet(&fleet, &agent)
            .expect_err("multiple live sessions must error");
        assert!(err.contains("2 active sessions"), "{err}");
        assert!(
            err.contains("session_a") && err.contains("session_b"),
            "{err}"
        );
        assert!(!err.contains("session_old"), "{err}");
        assert!(err.contains("--session"), "{err}");
    }

    #[test]
    fn generated_idempotency_keys_are_unique_and_prefixed() {
        let k1 = generate_idempotency_key("say").expect("say key 1");
        let k2 = generate_idempotency_key("say").expect("say key 2");
        let k3 = generate_idempotency_key("submit").expect("submit key");
        assert!(k1.as_str().starts_with("say-"), "{k1}");
        assert!(k3.as_str().starts_with("submit-"), "{k3}");
        assert_ne!(k1, k2);
    }

    #[test]
    fn parse_say_args_handles_positionals_flags_and_errors() {
        let basic =
            parse_say_args(&words(&["agent_supervisor", "please check main"])).expect("basic say");
        assert_eq!(
            basic.agent,
            AgentId::new("agent_supervisor").expect("valid")
        );
        assert_eq!(basic.message, "please check main");
        assert_eq!(basic.session, None);
        assert_eq!(basic.key, None);
        assert_eq!(basic.principal, Principal::new("human").expect("valid"));
        assert!(!basic.json);

        let full = parse_say_args(&words(&[
            "--json",
            "agent_supervisor",
            "--session",
            "session_9",
            "--key",
            "k-custom-1",
            "--principal",
            "owner",
            "--",
            "--help literal text",
        ]))
        .expect("full say");
        assert!(full.json);
        assert_eq!(
            full.session,
            Some(SessionId::new("session_9").expect("sid"))
        );
        assert_eq!(
            full.key
                .as_ref()
                .map(spawn_core::id::IdempotencyKey::as_str),
            Some("k-custom-1")
        );
        assert_eq!(full.principal.as_str(), "owner");
        assert_eq!(full.message, "--help literal text");

        assert!(parse_say_args(&words(&["agent_supervisor"])).is_err());
        assert!(parse_say_args(&words(&["agent_supervisor", "   "])).is_err());
        assert!(parse_say_args(&words(&["not_an_agent", "hi"])).is_err());
        assert!(parse_say_args(&words(&["agent_supervisor", "hi", "--unknown"])).is_err());
        assert!(parse_say_args(&words(&["agent_supervisor", "hi", "--session"])).is_err());
    }

    #[test]
    fn submit_validates_flags_before_opening_store() {
        let parse = |args: &[&str]| Flags::parse(&words(args)).expect("flag syntax");
        let input = r#"{"type":"input","text":"hi"}"#;
        assert!(
            submit(&parse(&[
                "--agent", "agent_x", "--action", input, "--extra", "1"
            ]))
            .is_err()
        );

        let err = submit(&parse(&["--agent", "agent_x", "--action", "not-json"]))
            .expect_err("bad action must fail without DB");
        assert!(err.contains("--action"), "{err}");

        assert!(submit(&parse(&["--agent", "invalid", "--action", input])).is_err());
    }
}
