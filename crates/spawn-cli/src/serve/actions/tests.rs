//! The action list's golden tests: the cases of web/test/home.test.ts
//! (`needsYou`), web/test/approvals.test.ts (`mergeActions`,
//! `actionCount`) and web/test/navigation.test.ts (`actionableHomeNeeds`,
//! `countOutageAlerts`) as they stood before issue #338, on the same
//! fixtures, sent as the boards' answers. Where the page's title was
//! `<title> · <agent's name>`, the answer carries the title, the subject
//! and the session the page names.

use serde_json::{Value, json};

use super::boards::Approval;
use super::fold::{fold, need_json};
use super::js::ms;
use super::needs::{Boards, Need, Resume, Source, Tone, needs_you};
use super::words::{Locale, alert_title, one_line};
use super::{Read, compose};

const NOW: i64 = 1_794_224_000_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const GIB: i64 = 1024 * 1024 * 1024;

fn with(mut base: Value, fields: Value) -> Value {
    for (key, value) in fields.as_object().expect("fields are an object") {
        base[key] = value.clone();
    }
    base
}

fn agent(session: &str, fields: Value) -> Value {
    let id = session.replace("session_", "agent_");
    let base = json!({
        "session_id": session, "agent_id": id, "role": "worker", "live": true,
        "judged_at_ms": null, "judgement": null,
    });
    with(base, fields)
}

fn mission(id: i64, name: &str, fields: Value) -> Value {
    let base = json!({
        "id": id, "text": name, "mission_name": name, "state": "active", "halted": null,
        "created_at_ms": NOW - 48 * HOUR, "updated_at_ms": NOW - HOUR, "tasks": [],
    });
    with(base, fields)
}

fn alert(key: &str, kind: &str, subject: &str, fields: Value) -> Value {
    let base = json!({
        "key": key, "kind": kind, "subject": subject, "state": "open", "fired_event_id": 1,
        "fired_at_ms": NOW - HOUR, "evidence": {}, "text": format!("{subject}: {kind}"),
    });
    with(base, fields)
}

fn escalation(session: &str, why: &str, told: bool, since: i64) -> Value {
    json!({
        "session_id": session, "agent_id": session.replace("session_", "agent_"), "why": why,
        "line": format!("{why} line"), "tag": format!("{session} 1"), "since_ms": since,
        "told": told, "told_at_ms": if told { json!(since) } else { Value::Null },
    })
}

/// The page's inputs: `base` in web/test/home.test.ts, with a supervisor
/// in the fleet (the page passed `missingAlwaysOn: 0` beside no agents).
struct Case {
    attention: Value,
    missions: Value,
    alerts: Value,
    agents: Value,
    health: Value,
    now: i64,
    locale: Locale,
}

impl Default for Case {
    fn default() -> Self {
        Self {
            attention: json!({
                "generated_at_ms": NOW, "pending": [], "told": [], "supervisor": null,
                "on_own_jobs": [], "holds": [], "warnings": [],
            }),
            missions: json!({ "missions": [], "residents": [], "holds": [] }),
            alerts: json!([]),
            agents: json!([agent(
                "session_supervisor_base",
                json!({ "role": "supervisor" })
            )]),
            health: json!({
                "disk": [{
                    "label": "workspace", "path": "/w", "free_bytes": 150 * GIB,
                    "warn_bytes": 20 * GIB, "floor_bytes": 2 * GIB,
                }],
                "memory": { "available_bytes": 10 * GIB, "total_bytes": 17 * GIB, "warn_bytes": 4 * GIB },
            }),
            now: NOW,
            locale: Locale::En,
        }
    }
}

impl Case {
    fn read(&self) -> Read {
        Read::from_bodies(
            Ok(self.attention.clone()),
            Ok(self.missions.clone()),
            Ok(self.alerts.clone()),
            Ok(json!({ "agents": self.agents, "health": self.health })),
            Ok(json!({ "items": [] })),
        )
    }

    /// "Needs you" in full (`needsYou`), as the answer says each item.
    fn needs(&self) -> Vec<Value> {
        let read = self.read();
        let boards = Boards {
            attention: read.attention.as_ref(),
            missions: read.missions.as_ref(),
            alerts: read.alerts.as_deref(),
            fleet: read.fleet.as_ref(),
        };
        needs_you(&boards, ms(self.now), self.locale)
            .iter()
            .map(need_json)
            .collect()
    }
}

fn keys(items: &[Value]) -> Vec<&str> {
    items
        .iter()
        .filter_map(|item| item["key"].as_str())
        .collect()
}

fn find<'a>(items: &'a [Value], key: &str) -> &'a Value {
    items
        .iter()
        .find(|item| item["key"] == key)
        .unwrap_or_else(|| panic!("no {key} in {items:?}"))
}

#[test]
fn a_stuck_alert_about_an_ended_session_is_moot_a_live_or_unknown_one_is_not() {
    let agents = json!([
        agent("session_supervisor_base", json!({ "role": "supervisor" })),
        agent("session_a", json!({ "live": false })),
        agent("session_b", json!({})),
    ]);
    let alerts = json!([
        alert("k1", "agent_stuck", "session_a", json!({})),
        alert("k2", "agent_stuck", "session_b", json!({})),
        alert("k3", "agent_stuck", "session_gone", json!({})),
        alert("k5", "judge_down", "session_a", json!({})),
        alert("k6", "x", "y", json!({ "state": "cleared" })),
    ]);
    let items = Case {
        agents,
        alerts: alerts.clone(),
        ..Case::default()
    }
    .needs();
    assert_eq!(
        keys(&items),
        ["alert:k2", "alert:k3", "alert:k5"],
        "k3: not guessed; k5: only agent_stuck"
    );
    // No fleet yet: nothing is guessed moot.
    let read = Read::from_bodies(
        Ok(Case::default().attention),
        Ok(Case::default().missions),
        Ok(alerts),
        Err("HTTP 500: down".to_string()),
        Ok(json!({ "items": [] })),
    );
    let answer = compose(&read, ms(NOW), Locale::En);
    let needs: Vec<&str> = answer["needs"]
        .as_array()
        .expect("needs")
        .iter()
        .filter_map(|item| item["key"].as_str())
        .collect();
    assert_eq!(needs, ["alert:k1", "alert:k2", "alert:k3", "alert:k5"]);
    assert_eq!(
        answer["unread"],
        json!([{ "board": "fleet", "error": "HTTP 500: down" }])
    );
}

#[test]
fn nothing_needs_you_on_a_quiet_day() {
    assert_eq!(Case::default().needs(), Vec::<Value>::new());
}

#[test]
fn a_halted_mission_is_one_item_to_act_on_and_its_halt_alert_is_not_said_twice() {
    let items = Case {
        missions: json!({ "missions": [mission(6, "Supply PA", json!({ "halted": "3 gate rejections in a row" }))] }),
        alerts: json!([alert("mission_halted:9", "mission_halted", "mission #6", json!({}))]),
        ..Case::default()
    }
    .needs();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["tone"], "act");
    assert_eq!(items[0]["command"], "spawn mission resume --id 6");
    assert_eq!(items[0]["title"], "Mission #6 Supply PA is halted");
}

#[test]
fn a_halted_missions_item_reads_its_reason_from_halted_and_its_resume_time_and_gone_from_halt() {
    let missions = json!({ "missions": [
        {
            "id": 6, "text": "Supply PA", "state": "active",
            "halted": "scenario floor: 2 scenarios gone",
            "halt": { "event": 991, "reason": "scenario floor: 2 scenarios gone", "at_ms": NOW - 2 * HOUR, "gone": ["010.sh", "011.sh"] },
            "tasks": [],
        },
        // An old halt with no event to resume: still one item, with its command.
        { "id": 7, "text": "Old", "state": "active", "halted": "3 rejections", "halt": { "event": null, "reason": "3 rejections" }, "tasks": [] },
    ]});
    let items = Case {
        missions,
        ..Case::default()
    }
    .needs();
    let six = find(&items, "halted:6");
    assert_eq!(six["resume"], json!({ "mission": 6, "halt": 991 }));
    assert_eq!(six["since_ms"], json!(NOW - 2 * HOUR));
    assert_eq!(
        six["detail"],
        "scenario floor: 2 scenarios gone; gone: 010.sh, 011.sh"
    );
    let seven = find(&items, "halted:7");
    assert_eq!(seven["resume"], Value::Null);
    assert_eq!(seven["detail"], "3 rejections");
    assert_eq!(seven["command"], "spawn mission resume --id 7");
}

#[test]
fn a_held_source_asks_when_it_expires_soon_or_a_task_waits_with_the_release_command() {
    let hold = |expires: i64, waiting: Value| {
        json!({ "missions": [], "residents": [], "holds": [{
            "source": "/src/supply.git", "hold": 7, "main": null, "by": "human", "reason": null,
            "held_at_ms": NOW - HOUR, "expires_ms": expires, "waiting": waiting,
        }]})
    };
    let far = Case {
        missions: hold(NOW + 2 * HOUR, json!([])),
        ..Case::default()
    }
    .needs();
    assert_eq!(far, Vec::<Value>::new(), "far from expiry, nothing waiting");
    let soon = Case {
        missions: hold(NOW + 10 * MIN, json!([])),
        ..Case::default()
    }
    .needs();
    assert_eq!(soon.len(), 1);
    assert_eq!(
        soon[0]["command"],
        "spawn mission release --source /src/supply.git"
    );
    assert_eq!(soon[0]["title"], "Source held, expires in 10 min");
    let waiting = Case {
        missions: hold(NOW + 2 * HOUR, json!([221])),
        ..Case::default()
    }
    .needs();
    assert_eq!(waiting[0]["detail"], "/src/supply.git · 1 task waiting");
}

#[test]
fn actions_come_first_told_escalations_and_a_short_disk_are_to_know() {
    let attention = with(
        Case::default().attention,
        json!({
            "pending": [escalation("session_w1", "attention", false, NOW - 5 * MIN)],
            "told": [escalation("session_w2", "stalled", true, NOW - 50 * MIN)],
        }),
    );
    let health = with(
        Case::default().health,
        json!({ "disk": [{ "label": "tmpdir", "path": "/t", "free_bytes": 5 * GIB, "warn_bytes": 20 * GIB, "floor_bytes": 2 * GIB }] }),
    );
    let items = Case {
        attention,
        health,
        ..Case::default()
    }
    .needs();
    let toned: Vec<(&Value, &Value)> = items
        .iter()
        .map(|item| (&item["tone"], &item["title"]))
        .collect();
    assert_eq!(
        toned,
        [
            (&json!("act"), &json!("Attention")),
            (&json!("know"), &json!("Stalled")),
            (&json!("know"), &json!("Disk tmpdir: 5.0 GiB free")),
        ]
    );
    assert_eq!(
        items[0]["session"], "session_w1",
        "an agent's escalation opens it"
    );
}

#[test]
fn an_alert_about_a_live_session_names_the_agent_and_opens_it_a_moot_one_is_absent() {
    let items = Case {
        agents: json!([
            agent("session_supervisor", json!({ "role": "supervisor" })),
            agent("session_old", json!({ "live": false }))
        ]),
        alerts: json!([
            alert("s1", "agent_stuck", "session_supervisor", json!({})),
            alert("s2", "agent_stuck", "session_old", json!({})),
        ]),
        ..Case::default()
    }
    .needs();
    assert_eq!(items.len(), 1);
    // The page shows "An agent looks stuck · supervisor": the title, then its
    // agent's name for the session.
    assert_eq!(items[0]["title"], "An agent looks stuck");
    assert_eq!(items[0]["subject"], "session_supervisor");
    assert_eq!(items[0]["session"], "session_supervisor");
}

fn idle_text(how: &str) -> String {
    format!(
        "mission #6 has had no task in work for {how} since its last task ended: its objective backlog has nothing open to assign"
    )
}

#[test]
fn a_mission_idle_item_says_how_long_as_of_now_from_its_since_ms() {
    let since = NOW - 31 * HOUR;
    let idle = alert(
        "mission_idle:6:40",
        "mission_idle",
        "mission #6",
        json!({
            "fired_at_ms": since + 15 * MIN,
            "evidence": { "mission": 6, "since_ms": since, "event_id": 40, "idle_ms": 15 * MIN, "reading_ms": since + 15 * MIN },
            "text": idle_text("15 min"),
        }),
    );
    let detail = |now: i64| {
        let items = Case {
            now,
            alerts: json!([idle]),
            ..Case::default()
        }
        .needs();
        find(&items, "alert:mission_idle:6:40")["detail"].clone()
    };
    assert_eq!(detail(NOW), idle_text("31 h"));
    assert_eq!(detail(since + 72 * HOUR), idle_text("3 d"));
    assert_eq!(detail(since + 25 * MIN), idle_text("25 min"));
    assert_eq!(detail(since + 21 * HOUR + 25 * MIN), idle_text("21 h"));
    let zh = Case {
        locale: Locale::Zh,
        alerts: json!([alert(
            "mission_idle:6:40",
            "mission_idle",
            "mission #6",
            json!({ "evidence": { "since_ms": since } })
        )]),
        ..Case::default()
    }
    .needs();
    assert_eq!(
        zh[0]["detail"],
        "mission #6 距上个任务结束已空闲 31 小时：其目标待办中暂无可分配任务"
    );
}

#[test]
fn an_alert_without_a_numeric_since_ms_keeps_its_text_and_other_alerts_are_as_today() {
    let text = idle_text("15 min");
    for since in [Value::Null, json!("1000")] {
        let idle = alert(
            "mission_idle:6:40",
            "mission_idle",
            "mission #6",
            json!({ "evidence": { "mission": 6, "since_ms": since }, "text": text }),
        );
        assert_eq!(
            Case {
                alerts: json!([idle]),
                ..Case::default()
            }
            .needs()[0]["detail"],
            text
        );
    }
    let missing = alert(
        "mission_idle:6:40",
        "mission_idle",
        "mission #6",
        json!({ "evidence": { "mission": 6 }, "text": text }),
    );
    assert_eq!(
        Case {
            alerts: json!([missing]),
            ..Case::default()
        }
        .needs()[0]["detail"],
        text
    );
    let bare = alert(
        "mission_idle:6:41",
        "mission_idle",
        "mission #6",
        json!({ "evidence": null, "text": text }),
    );
    assert_eq!(
        Case {
            alerts: json!([bare]),
            ..Case::default()
        }
        .needs()[0]["detail"],
        text
    );
    let other = alert(
        "disk:/",
        "disk_low",
        "/",
        json!({ "evidence": { "since_ms": NOW - 31 * HOUR }, "text": "disk is low" }),
    );
    assert_eq!(
        Case {
            alerts: json!([other]),
            ..Case::default()
        }
        .needs()[0]["detail"],
        "disk is low"
    );
}

#[test]
fn a_dispatcher_stall_reads_as_one_line_another_keeps_its_first_clause_the_whole_is_kept() {
    assert_eq!(
        one_line(
            "task #221 (mission #6) has not moved from step judgement for 1h31m (bound 1h00m): the gate of mission #6 judges it next; ready since task.reported",
            Locale::En,
        ),
        "T221 waiting for its judgement 1h31m (bound 1h)"
    );
    assert_eq!(
        one_line("disk space on this host: 1.2 GiB free", Locale::En),
        "disk space on this host"
    );
    assert_eq!(one_line("no colon here", Locale::En), "no colon here");
    assert_eq!(
        one_line(
            "task #9 has not moved from step gate run for 0h45m (bound 0h30m))",
            Locale::Zh
        ),
        "T9 在 gate run 阶段等待 45m（上限 0h30m)）"
    );
    let told = json!({
        "session_id": "session_resident_supply", "agent_id": "agent_resident_supply", "why": "stalled",
        "line": "task #221 (mission #6) has not moved from step judgement for 1h31m (bound 1h00m): the gate judges it next",
        "tag": "t 1", "since_ms": NOW - 50 * MIN, "told": true, "told_at_ms": NOW - 50 * MIN,
    });
    let attention = with(Case::default().attention, json!({ "told": [told] }));
    let items = Case {
        attention,
        ..Case::default()
    }
    .needs();
    assert_eq!(
        items[0]["detail"],
        "T221 waiting for its judgement 1h31m (bound 1h) · the supervisor was told"
    );
    assert!(
        items[0]["full"].as_str().is_some_and(|full| full.ends_with("the gate judges it next (the supervisor was told)")),
        "{items:?}"
    );
}

#[test]
fn a_stuck_alert_not_scored_since_it_fired_is_stale_to_know_a_fresh_score_keeps_it() {
    let fired = NOW - 9 * HOUR;
    let stuck = alert(
        "agent_stuck:session_supervisor:1",
        "agent_stuck",
        "session_supervisor",
        json!({ "fired_at_ms": fired, "evidence": { "stuck": 0.52 } }),
    );
    let judged = |score: Value, at: i64| {
        let reason = if score.is_null() {
            json!("JUDGE_UNAVAILABLE")
        } else {
            Value::Null
        };
        json!([agent(
            "session_supervisor",
            json!({ "role": "supervisor", "judged_at_ms": at, "judgement": { "state": "WAITING", "stuck": score, "judge": "jev", "reason": reason } }),
        )])
    };
    let case = |agents: Value| {
        Case {
            agents,
            alerts: json!([stuck.clone()]),
            ..Case::default()
        }
        .needs()
    };
    let unscored = case(judged(Value::Null, NOW - 52 * MIN));
    assert_eq!(unscored[0]["tone"], "know");
    assert_eq!(
        unscored[0]["detail"],
        "scored stuck 0.52 9 h ago; not scored since (its latest judgement, 52 min ago, has no score: JUDGE_UNAVAILABLE)"
    );
    assert_eq!(
        case(judged(json!(0.7), NOW - 52 * MIN))[0]["tone"],
        "act",
        "a later score of 0.7: still stuck"
    );
    assert_eq!(
        case(judged(Value::Null, fired - MIN))[0]["tone"],
        "act",
        "judged before it fired: its own score"
    );
}

#[test]
fn each_alert_kind_has_its_own_title_in_both_languages() {
    for (kind, en) in [
        (
            "source_away",
            "A mission's source is not a directory on this host",
        ),
        ("controller_behind", "A landing waits for its deploy"),
        ("deploy_failed", "A deploy failed"),
        ("validator_defect", "A validator fails on main too"),
        ("guardrail_out_of_range", "A guardrail is out of its range"),
        ("backup_stale", "A backup is late"),
        ("admission_wait", "Work waits for room"),
        ("some_new_kind", "some new kind"),
    ] {
        assert_eq!(alert_title(kind, false, Locale::En), en);
    }
    assert_eq!(
        alert_title("integrator_down", false, Locale::Zh),
        "集成器离线"
    );
    assert_eq!(
        alert_title("message_not_taken", true, Locale::Zh),
        "输入消息后尚未读取到会话日志"
    );
}

#[test]
fn an_owner_landings_old_per_mission_validator_alerts_are_one_item_naming_every_mission() {
    let old = |mission: i64| {
        alert(
            &format!("validator_defect:{mission}:003.sh:130068"),
            "validator_defect",
            &format!("mission #{mission}"),
            json!({
                "evidence": { "event_id": 130_068, "mission": mission, "owner": true, "request": 129_675, "scenario": "003.sh" },
                "text": format!("mission #{mission}: the owner's landing (request #129675) was accepted without 003.sh"),
            }),
        )
    };
    let per_source = alert(
        "validator_defect:/s:v1.sh:20",
        "validator_defect",
        "/s (mission #4)",
        json!({ "evidence": { "event_id": 20, "source": "/s", "missions": [4], "owner": true, "scenario": "v1.sh" } }),
    );
    let task = |mission: i64| {
        alert(
            &format!("validator_defect:{mission}:028.sh:11"),
            "validator_defect",
            &format!("mission #{mission}"),
            json!({ "evidence": { "event_id": 11, "mission": mission, "owner": false, "scenario": "028.sh" } }),
        )
    };
    let items = Case {
        alerts: json!([old(7), old(4), per_source, task(4), task(5)]),
        ..Case::default()
    }
    .needs();
    let shown: Vec<(&Value, &Value, &Value)> = items
        .iter()
        .map(|item| (&item["title"], &item["subject"], &item["judge"]))
        .collect();
    let title = json!("A validator fails on main too");
    assert_eq!(
        shown,
        [
            (&title, &json!("mission #4, mission #7"), &Value::Null),
            (
                &title,
                &json!("/s (mission #4)"),
                &json!("spawn alert judge validator_defect:/s:v1.sh:20 false|stale|duplicate")
            ),
            (
                &title,
                &json!("mission #4"),
                &json!("spawn alert judge validator_defect:4:028.sh:11 false|stale|duplicate")
            ),
            (
                &title,
                &json!("mission #5"),
                &json!("spawn alert judge validator_defect:5:028.sh:11 false|stale|duplicate")
            ),
        ]
    );
    assert_eq!(
        items[0]["session"],
        Value::Null,
        "a mission list is no session"
    );
    let cleared = json!([
        with(old(4), json!({ "state": "cleared" })),
        with(old(7), json!({ "state": "cleared" }))
    ]);
    assert_eq!(
        Case {
            alerts: cleared,
            ..Case::default()
        }
        .needs(),
        Vec::<Value>::new()
    );
}

#[test]
fn an_owners_landing_request_waiting_has_its_title_and_the_withdrawal_as_its_command() {
    let waiting = alert(
        "owner_request_waiting:135555",
        "owner_request_waiting",
        "/live/missions/spawn.git",
        json!({
            // A command field it does not have must not be read instead.
            "evidence": { "request": 135_555, "commit": "a9e3c0c7", "withdraw": "spawn mission push --withdraw 135555" },
            "text": "the owner's landing request #135555 (a9e3c0c7) on /live/missions/spawn.git has had no outcome for 1 h",
        }),
    );
    let items = Case {
        alerts: json!([waiting.clone()]),
        ..Case::default()
    }
    .needs();
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0]["title"],
        "An owner's landing waits for its verdict"
    );
    assert_eq!(items[0]["subject"], "/live/missions/spawn.git");
    assert_eq!(items[0]["command"], "spawn mission push --withdraw 135555");
    assert_eq!(items[0]["tone"], "act");
    assert_eq!(items[0]["detail"], waiting["text"]);
    // Another kind's `withdraw` is no command of its own.
    let other = alert(
        "x:1",
        "deploy_failed",
        "deploy",
        json!({ "evidence": { "withdraw": "spawn mission push --withdraw 1" } }),
    );
    assert_eq!(
        Case {
            alerts: json!([other]),
            ..Case::default()
        }
        .needs()[0]["command"],
        Value::Null
    );
}

#[test]
fn a_message_not_taken_says_whether_spawn_read_the_transcript_since_it_was_typed() {
    let unread = alert(
        "message_not_taken:41",
        "message_not_taken",
        "session_resident",
        json!({ "evidence": { "command": 41, "typed": true, "read_since_typed": 0 } }),
    );
    let heard = alert(
        "message_not_taken:42",
        "message_not_taken",
        "session_worker",
        json!({ "evidence": { "command": 42, "typed": true, "read_since_typed": 3 } }),
    );
    let older = alert(
        "message_not_taken:43",
        "message_not_taken",
        "session_old",
        json!({ "evidence": { "command": 43, "typed": true } }),
    );
    let items = Case {
        alerts: json!([unread, heard, older]),
        ..Case::default()
    }
    .needs();
    let titles: Vec<&Value> = items.iter().map(|item| &item["title"]).collect();
    assert_eq!(
        titles,
        [
            &json!("Spawn has read nothing of a transcript since a message was typed"),
            &json!("A message was not taken"),
            &json!("A message was not taken"),
        ],
        "no evidence: said as before, never guessed"
    );
}

#[test]
fn each_alert_names_the_verb_that_judges_it_and_nothing_else_does() {
    let items = Case {
        alerts: json!([alert("memory_low:1", "memory_low", "host", json!({}))]),
        ..Case::default()
    }
    .needs();
    assert_eq!(
        find(&items, "alert:memory_low:1")["judge"],
        "spawn alert judge memory_low:1 false|stale|duplicate"
    );
    let halted = Case {
        missions: json!({ "missions": [mission(3, "M", json!({ "halted": "x" }))] }),
        ..Case::default()
    }
    .needs();
    assert!(halted.iter().all(|item| item["judge"].is_null()));
}

#[test]
fn an_approved_resident_not_running_and_the_dispatchers_warnings_are_to_know() {
    let missions = json!({
        "missions": [], "holds": [],
        "residents": [
            { "name": "supply", "state": "Approved", "agent_id": "agent_resident_supply", "session_id": null },
            { "name": "old", "state": "retired", "agent_id": "agent_resident_old" },
        ],
    });
    let attention = with(
        Case::default().attention,
        json!({ "warnings": ["missions: unreadable", 3] }),
    );
    let items = Case {
        missions,
        attention,
        agents: json!([]),
        ..Case::default()
    }
    .needs();
    assert_eq!(keys(&items), ["liveness", "warning:0"]);
    assert_eq!(
        items[0]["title"], "2 always-on agents are not running",
        "the supervisor and supply"
    );
    assert_eq!(items[1]["detail"], "missions: unreadable");
}

/// web/test/approvals.test.ts' `/api/approvals` answer.
fn queue() -> Vec<Approval> {
    let answer = json!({ "generated_at_ms": 1000, "items": [
        {
            "id": "session_worker_a:3f2c00000000beef", "kind": "choice", "session_id": "session_worker_a",
            "label": "Do you want to run this command?",
            "options": [
                { "id": "1", "label": "Yes", "keys": ["digit1"], "action": "allow" },
                { "id": "bad", "label": "?", "keys": [], "action": "explode" },
            ],
        },
        { "id": "session_worker_b:00000000000000aa", "kind": "attention", "session_id": "session_worker_b", "options": [] },
        {
            "id": "mission:7:4412", "kind": "mission_halted", "session_id": null,
            "options": [{ "id": "resume", "label": "Resume the mission", "keys": [], "action": "resume" }],
            "resume": { "endpoint": "/api/missions/7/resume", "halt": 4412 },
        },
        { "id": "x", "kind": "mystery" },
        { "kind": "choice" },
    ]});
    Approval::list(&answer).expect("a queue")
}

fn need(key: &str, session: Option<&str>, resume: Option<Resume>, tone: Tone) -> Need {
    Need {
        key: key.to_string(),
        tone,
        source: resume.map_or(Source::Question, |resume| Source::Halted {
            resume: Some(resume),
        }),
        title: String::new(),
        detail: None,
        full: None,
        since_ms: None,
        command: None,
        session: session.map(str::to_string),
    }
}

#[test]
fn each_thing_is_said_once_a_halted_mission_and_a_waiting_session_are_the_needs_a_prompt_the_queues()
 {
    let queue = queue();
    assert_eq!(queue.len(), 3, "an item of no id or kind is left out");
    let needs = [
        need(
            "halted:7",
            None,
            Some(Resume {
                mission: 7.0,
                halt: 4412.0,
            }),
            Tone::Act,
        ),
        need("question:b", Some("session_worker_b"), None, Tone::Act),
        need("alert:a", Some("session_worker_a"), None, Tone::Act),
        need("disk", None, None, Tone::Know),
    ];
    let folded = fold(&needs, &queue);
    let ids: Vec<&str> = folded
        .approvals
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(ids, ["session_worker_a:3f2c00000000beef"]);
    let behind: Vec<(&str, &[&str])> = folded
        .needs
        .iter()
        .map(|(need, behind)| (need.key.as_str(), behind.as_slice()))
        .collect();
    let prompt = ["session_worker_a:3f2c00000000beef"];
    assert_eq!(
        behind,
        [
            ("halted:7", &[][..]),
            ("question:b", &[][..]),
            ("alert:a", &prompt[..]),
            ("disk", &[][..]),
        ]
    );
    let shown: Vec<&str> = folded.shown().map(|need| need.key.as_str()).collect();
    assert_eq!(shown, ["halted:7", "question:b", "disk"]);
    // The badge and the card count the same: every kept approval, and needs to act on.
    assert_eq!(folded.act(), 1 + 2);
    // With no needs, the queue is shown whole.
    assert_eq!(fold(&[], &queue).approvals.len(), queue.len());
}

#[test]
fn home_keeps_critical_outage_and_owner_alerts_and_halted_missions_and_quiets_the_noisy_ones() {
    let now = NOW;
    let at = |ago: i64| json!({ "fired_at_ms": now - ago });
    let alerts = json!([
        with(
            alert(
                "deploy_failed:abc",
                "deploy_failed",
                "deploy",
                json!({ "text": "deploy failed on v1", "evidence": null })
            ),
            at(60_000)
        ),
        with(
            alert(
                "integrator_down",
                "integrator_down",
                "integrator",
                json!({ "evidence": null })
            ),
            at(60_000)
        ),
        with(
            alert(
                "owner_request_waiting:7",
                "owner_request_waiting",
                "landing #7",
                json!({ "evidence": { "withdraw": "spawn mission push --withdraw 7" } })
            ),
            at(60_000)
        ),
        with(
            alert(
                "agent_stuck:s1",
                "agent_stuck",
                "s1",
                json!({ "evidence": { "stuck": 0.9, "command": "spawn task restart --id 12" } })
            ),
            at(120_000)
        ),
        with(
            alert(
                "agent_stuck:s_stale",
                "agent_stuck",
                "s_stale",
                json!({ "evidence": { "stuck": 0.7 } })
            ),
            at(180_000)
        ),
        with(
            alert(
                "mission_idle:6:40",
                "mission_idle",
                "mission #6",
                json!({ "evidence": null })
            ),
            at(60_000)
        ),
        with(
            alert(
                "backup_stale:pg",
                "backup_stale",
                "pg",
                json!({ "evidence": null })
            ),
            at(60_000)
        ),
        with(
            alert(
                "admission_wait:w",
                "admission_wait",
                "pool",
                json!({ "evidence": null })
            ),
            at(60_000)
        ),
        with(
            alert(
                "validator_defect:1",
                "validator_defect",
                "main",
                json!({ "evidence": null })
            ),
            at(60_000)
        ),
        with(
            alert(
                "message_not_taken:s1",
                "message_not_taken",
                "s1",
                json!({ "evidence": null })
            ),
            at(60_000)
        ),
        with(
            alert(
                "source_away:4",
                "source_away",
                "mission #4",
                json!({ "evidence": null })
            ),
            at(60_000)
        ),
        with(
            alert(
                "guardrail_out_of_range:disk",
                "guardrail_out_of_range",
                "disk",
                json!({ "evidence": null })
            ),
            at(60_000)
        ),
    ]);
    let agents = json!([
        { "session_id": "s1", "agent_id": "w1", "live": true, "judged_at_ms": now - 10_000, "judgement": { "stuck": 0.9, "reason": "looping" } },
        { "session_id": "s_stale", "agent_id": "w_stale", "live": true, "judged_at_ms": now - 5_000, "judgement": { "stuck": null, "reason": "judge skipped" } },
    ]);
    let missions = json!({ "missions": [{
        "id": 4, "text": "Mission Four", "state": "active", "halted": "scenario failed",
        "halt": { "event": 99, "at_ms": now - 30_000, "gone": null }, "tasks": [],
    }], "residents": [], "holds": [] });
    let read = Read::from_bodies(
        Err("HTTP 503: busy".to_string()),
        Ok(missions),
        Ok(alerts),
        Ok(json!({ "agents": agents })),
        Ok(json!({ "items": [] })),
    );
    let answer = compose(&read, ms(now), Locale::Zh);
    let needs = answer["needs"].as_array().expect("needs");
    assert_eq!(
        keys(needs),
        [
            "alert:agent_stuck:s1",
            "alert:deploy_failed:abc",
            "alert:integrator_down",
            "alert:owner_request_waiting:7",
            "halted:4"
        ]
    );
    assert_eq!(needs[1]["title"], "部署失败");
    assert_eq!(needs[0]["command"], "spawn task restart --id 12");
    assert_eq!(
        answer["counts"],
        json!({ "act": 5, "know": 0, "needs_act": 5, "outages": 2 }),
        "deploy_failed and integrator_down count as outages"
    );
    assert_eq!(
        answer["unread"],
        json!([{ "board": "attention", "error": "HTTP 503: busy" }])
    );
    assert_eq!(answer["generated_at_ms"], json!(now));
}

#[test]
fn the_answer_holds_a_need_behind_its_prompt_and_counts_the_badge_and_the_card_alike() {
    let missions = json!({ "missions": [mission(7, "Seven", json!({ "halted": "gate failed twice", "halt": { "event": 4412, "at_ms": NOW - HOUR } }))] });
    let alerts = json!([alert(
        "agent_stuck:a",
        "agent_stuck",
        "session_worker_a",
        json!({})
    )]);
    let agents = json!([
        agent("session_supervisor_base", json!({ "role": "supervisor" })),
        agent("session_worker_a", json!({})),
    ]);
    let case = Case {
        missions,
        alerts,
        agents,
        ..Case::default()
    };
    let read = Read {
        approvals: Some(queue()),
        ..case.read()
    };
    let answer = compose(&read, ms(NOW), Locale::En);
    assert_eq!(
        keys(answer["needs"].as_array().expect("needs")),
        ["halted:7", "alert:agent_stuck:a"]
    );
    assert_eq!(answer["needs"][0]["behind"], json!([]));
    assert_eq!(
        answer["needs"][1]["behind"],
        json!(["session_worker_a:3f2c00000000beef"]),
        "a prompt in the queue answers it"
    );
    let approvals: Vec<&Value> = answer["approvals"]
        .as_array()
        .expect("approvals")
        .iter()
        .map(|item| &item["id"])
        .collect();
    assert_eq!(
        approvals,
        [
            &json!("session_worker_a:3f2c00000000beef"),
            &json!("session_worker_b:00000000000000aa")
        ]
    );
    assert_eq!(
        answer["counts"],
        json!({ "act": 3, "know": 0, "needs_act": 2, "outages": 0 })
    );
    assert_eq!(
        answer["needs"][0]["resume"],
        json!({ "mission": 7, "halt": 4412 })
    );
}
