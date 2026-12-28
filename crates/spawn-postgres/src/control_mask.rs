//! Credential masking for control records outside verbatim structural paths.

use serde_json::Value;
use spawn_core::redact::redact;

/// Byte limit for human/CLI task restart and reassign reasons.
pub(crate) const RESTART_REASON_BYTES: usize = 2000;

#[must_use]
pub(crate) fn masked_within(text: &str, limit: usize, chars: bool) -> String {
    let size = |text: &str| {
        if chars {
            text.chars().count()
        } else {
            text.len()
        }
    };
    let mut out = redact(text);
    if size(text) > limit || size(&out) <= limit {
        return out;
    }
    let end = if chars {
        out.char_indices()
            .nth(limit)
            .map_or(out.len(), |(at, _)| at)
    } else {
        let mut end = limit;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        end
    };
    out.truncate(end);
    out
}

#[must_use]
pub(crate) fn masked_reason(reason: Option<&str>, limit: usize, chars: bool) -> Option<String> {
    reason.map(|r| masked_within(r, limit, chars))
}

const VERBATIM: &[&str] = &[
    "type",
    "id",
    "mission_id",
    "agent_id",
    "session_id",
    "execution_id",
    "objective",
    "judging",
    "key",
    "subject",
    "digest",
    "halt",
    "task",
    "request",
    "hold",
    "command_id",
    "pause_event",
    "solved",
    "missions",
    "clear",
    "gone",
    "gates",
    "waiting",
    "without_baseline",
    "n",
    "base",
    "candidate",
    "handoff_commit",
    "handoff_digest",
    "verifier",
    "verifier_digest",
    "attestation_signature",
    "pushed",
    "main",
    "commit",
    "ref",
    "head",
    "head_base",
    "main_now",
    "main_read",
    "from",
    "to",
    "source",
    "sources",
    "project",
    "verdict",
    "head_verdict",
    "revision",
    "evidence",
    "class",
    "kind",
    "state",
    "cause",
    "by",
    "path",
    "judge",
    "name",
    "area",
    "result",
    "sealed_with",
    "escalate",
    "alert",
    "agrees",
    "chain",
    "yielded",
    "parked",
    "notice",
    "accepted",
    "ok",
    "gated",
    "urgent",
    "check",
    "scenario",
    "scenarios",
    "sensitive",
    "validator_defects",
    "scenario_names",
    "verified_tests",
    "exits",
    "unequal",
    "fact.on",
    "fact.scenario",
    "fact.runs",
    "fact.tree",
    "fact.failures",
    "evidence.from_ms",
    "evidence.reason",
    "evidence.task",
    "evidence.credentials.path",
    "inputs.*",
    "env.*",
    "head_inputs.*",
    "primary_env.*",
    "keys",
    "bundle",
    "manifest",
    "host",
    "account",
    "gate",
    "accept",
    "budget",
    "objectives.*",
    "table",
    "row.*",
    "created_by",
    "model",
    "reissue_of",
    "continues",
    "reassign_of",
    "brief",
    "origin",
];

const LIMITED: &[(&str, &str)] = &[
    ("backup.drilled.transcripts", "reason"),
    ("backup.drilled.missions", "reason"),
    ("backup.drilled.controllers", "reason"),
    ("backup.drilled.sync", "reason"),
    ("deploy.finished", "reason"),
    ("objective.verified", "how"),
    ("objective.retired", "reason"),
];

const LIMIT: usize = 500;

fn verbatim(path: &str) -> bool {
    VERBATIM.iter().any(|entry| match entry.strip_suffix(".*") {
        Some(root) => path == root || path.strip_prefix(root).is_some_and(|r| r.starts_with('.')),
        None => path == *entry,
    })
}

fn walk(value: &mut Value, path: &str) {
    match value {
        Value::String(text) if !verbatim(path) => *text = redact(text),
        Value::Array(items) => items.iter_mut().for_each(|item| walk(item, path)),
        Value::Object(fields) => {
            for (key, field) in fields.iter_mut() {
                let inner = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                walk(field, &inner);
            }
        }
        _ => {}
    }
}

fn limited(original: &str, masked: String) -> String {
    if original.chars().count() <= LIMIT && masked.chars().count() > LIMIT {
        masked.chars().take(LIMIT).collect()
    } else {
        masked
    }
}

#[must_use]
pub(crate) fn masked(record: &Value) -> Value {
    let mut stored = record.clone();
    walk(&mut stored, "");
    let kind = record["type"].as_str().unwrap_or_default();
    for (limited_kind, field) in LIMITED {
        if *limited_kind == kind
            && let (Some(original), Some(Value::String(text))) =
                (record[*field].as_str(), stored.get_mut(*field))
        {
            *text = limited(original, std::mem::take(text));
        }
    }
    stored
}

/// Mask `text` as stored for top-level `field` on a control record of `kind`.
#[must_use]
pub fn stored_text(kind: &str, field: &str, text: &str) -> String {
    if verbatim(field) {
        return text.to_string();
    }
    let clean = redact(text);
    if LIMITED.contains(&(kind, field)) {
        limited(text, clean)
    } else {
        clean
    }
}

#[cfg(test)]
mod tests {
    use super::{LIMIT, LIMITED, VERBATIM, masked, stored_text};
    use serde_json::{Value, json};

    const TOKEN: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    const BEARER: &str = "Bearer ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    const URL: &str = "postgres://spawn:hunter2secret@db.example/spawn";

    fn free(text: &Value) -> &str {
        text.as_str().expect("a string")
    }

    #[test]
    fn free_text_is_masked_wherever_it_is() {
        let record = json!({
            "type": "task.gated", "id": 7, "verdict": "rejected",
            "log": format!("| curl -H 'Authorization: {BEARER}'\n| PGPASSWORD=s3cret psql"),
            "note": format!("the gate printed {TOKEN}"),
            "reason": format!("connect {URL}"),
            "fact": {"on": "candidate", "reason": format!("token {TOKEN}")},
            "failures": [{"test": "t", "message": format!("PGPASSWORD=s3cret {TOKEN}"), "class": "regression"}],
            "a_new_key": format!("api_key={TOKEN}"),
        });
        let stored = masked(&record);
        for text in [
            free(&stored["log"]),
            free(&stored["note"]),
            free(&stored["reason"]),
            free(&stored["fact"]["reason"]),
            free(&stored["failures"][0]["message"]),
            free(&stored["a_new_key"]),
        ] {
            assert!(
                text.contains("[redacted]")
                    && !text.contains(TOKEN)
                    && !text.contains("s3cret")
                    && !text.contains("hunter2secret"),
                "{text}"
            );
        }
        assert!(free(&stored["reason"]).contains("postgres://spawn:"));
        assert_eq!(
            (&stored["verdict"], &stored["id"]),
            (&json!("rejected"), &json!(7))
        );
    }

    #[test]
    fn every_verbatim_path_keeps_its_bytes() {
        let secret = format!("PGPASSWORD=s3cret {BEARER} {URL}");
        for entry in VERBATIM {
            let path = entry
                .strip_suffix(".*")
                .map_or_else(|| (*entry).to_string(), |r| format!("{r}.inner"));
            let mut record = json!({"type": "x"});
            let mut cursor = &mut record;
            let parts: Vec<&str> = path.split('.').collect();
            for (index, part) in parts.iter().enumerate() {
                if index + 1 == parts.len() {
                    cursor[*part] = if *entry == "type" {
                        json!(secret)
                    } else {
                        json!([secret, secret])
                    };
                } else {
                    if cursor.get(*part).is_none() {
                        cursor[*part] = json!({});
                    }
                    cursor = &mut cursor[*part];
                }
            }
            assert_eq!(masked(&record), record, "{entry}");
        }
        let stored = masked(&json!({"type": "x", "idle": secret, "envelope": secret,
            "fact": {"reason": secret}, "evidence": {"text": secret}, "inputsx": secret}));
        for val in [
            &stored["idle"],
            &stored["envelope"],
            &stored["inputsx"],
            &stored["fact"]["reason"],
            &stored["evidence"]["text"],
        ] {
            assert!(!free(val).contains("s3cret"));
        }
    }

    #[test]
    fn the_keys_readers_need_whole_stay_whole() {
        let record = json!({
            "type": "alert.fired",
            "key": "source_away:https://bot:tok3n@example.com/x.git",
            "subject": "mission #4",
            "source": "https://bot:tok3n@example.com/x.git",
            "sources": ["https://bot:tok3n@example.com/x.git"],
            "env": {"PATH": "/usr/bin", "SPAWN_TOKEN_FILE": "/run/secret_token=abc"},
            "inputs": {"candidate": "a".repeat(40), "env": {"api_key": "x=y"}},
            "row": {"note": "PGPASSWORD=kept-as-the-legacy-row-was"},
            "gate": "/srv/gate?token=abc",
            "keys": ["postgres/hourly/spawn.dump.gpg?secret=abc"],
            "fact": {"on": "candidate", "scenario": "092.sh", "runs": 2, "tree": "candidate"},
            "judging": "j-PGPASSWORD=1",
            "base": "b".repeat(40), "candidate": "c".repeat(40), "main": "d".repeat(40),
            "head": "e".repeat(40), "from": "f".repeat(40), "to": "0".repeat(40),
        });
        assert_eq!(masked(&record), record);
        for value in [
            &record["key"],
            &record["source"],
            &record["env"]["SPAWN_TOKEN_FILE"],
            &record["row"]["note"],
            &record["gate"],
            &record["keys"][0],
            &record["judging"],
        ] {
            let text = free(value);
            assert_ne!(spawn_core::redact::redact(text), text, "{text}");
        }
    }

    #[test]
    fn a_limited_reason_is_cut_back_to_its_limit_and_log_never() {
        let tail = " PWD=x";
        let reason = format!("{}{tail}", "r".repeat(LIMIT - tail.len()));
        assert_eq!(reason.chars().count(), LIMIT);
        let stored = masked(
            &json!({"type": "deploy.finished", "ok": false, "head": "h", "by": "landing", "reason": reason}),
        );
        let text = free(&stored["reason"]);
        assert_eq!(text.chars().count(), LIMIT);
        assert!(!text.contains("PWD=x"), "{text}");
        let over = format!("{}{tail}", "r".repeat(LIMIT));
        assert!(
            free(&masked(&json!({"type": "deploy.finished", "reason": over}))["reason"])
                .chars()
                .count()
                > LIMIT
        );
        let log = format!("{}{tail}", "l".repeat(LIMIT - tail.len()));
        assert!(
            free(&masked(&json!({"type": "deploy.finished", "log": log}))["log"])
                .chars()
                .count()
                > LIMIT
        );
    }

    #[test]
    fn only_a_limited_record_s_own_field_is_cut_and_stored_text_agrees() {
        let tail = " PWD=x";
        let text = format!("{}{tail}", "r".repeat(LIMIT - tail.len()));
        for (kind, field) in LIMITED {
            let stored = masked(&json!({"type": kind, (*field): text}));
            let value = free(&stored[*field]);
            assert_eq!(value.chars().count(), LIMIT, "{kind} {field}");
            assert!(!value.contains("PWD=x") && stored_text(kind, field, &text) == value);
        }
        for (kind, field) in [
            ("source.push_no_verdict", "reason"),
            ("deploy.finished", "how"),
            ("objective.verified", "reason"),
            ("task.gated", "reason"),
        ] {
            let stored = masked(&json!({"type": kind, field: text}));
            let value = free(&stored[field]);
            assert!(
                value.chars().count() > LIMIT
                    && !value.contains("PWD=x")
                    && stored_text(kind, field, &text) == value
            );
        }
        assert_eq!(stored_text("task.gated", "base", URL), URL);
    }

    #[test]
    fn a_verdicts_project_path_survives_masking_whole() {
        let project = format!("/srv/PGPASSWORD=s3cret/.sources/{TOKEN}-0123456789abcdef.git");
        assert_ne!(spawn_core::redact::redact(&project), project);
        let record = json!({"type": "task.gated", "id": 9, "verdict": "accepted",
            "base": "b".repeat(40), "candidate": "c".repeat(40),
            "project": project, "note": format!("token {TOKEN}")});
        let stored = masked(&record);
        assert_eq!(stored["project"], record["project"]);
        assert_eq!(stored_text("task.gated", "project", &project), project);
        assert!(free(&stored["note"]).contains("[redacted]"), "{stored}");
    }

    #[test]
    fn a_record_without_a_credential_is_unchanged() {
        let record = json!({"type": "task.gated", "id": 3, "verdict": "rejected",
            "log": "| stage gate rejected 400ms regression: 092.sh must still pass",
            "note": "092.sh failed", "reason": "regression",
            "failures": [{"test": "a::b", "message": "assertion failed"}]});
        assert_eq!(masked(&record), record);
    }
}
