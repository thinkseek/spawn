//! The open alerts in "Needs you" (web/src/home.ts before issue #338):
//! a stuck alert about an ended session is moot and left out
//! (`alertMoot`); one whose session was judged since without a score is
//! stale, to know (`alertStale`); a halted mission's alert is said once,
//! by its mission; an owner landing's per-mission validator alerts from
//! before objective 056 are one item (`foldedDefects`); a `mission_idle`
//! alert counts its time as of now (objective 071); each names its own
//! command (`evidence.command`, or an owner's request's
//! `evidence.withdraw`) and the verb that judges it (objective 092).

use serde_json::Value;

use super::boards::{Agent, Alert};
use super::js::{js_num, js_string, num, to_fixed};
use super::needs::{Need, Source, Tone};
use super::words::{Locale, age_text, alert_title, idle_words};

/// The owner's verb for an alert that should not have been raised.
pub(super) fn judge_command(key: &str) -> String {
    format!("spawn alert judge {key} false|stale|duplicate")
}

fn agent<'a>(alert: &Alert, agents: Option<&'a [Agent]>) -> Option<&'a Agent> {
    agents?
        .iter()
        .find(|agent| agent.session_id == alert.subject)
}

/// A stuck alert about a session that has ended: nothing left to act on.
/// An unknown session (no fleet, or a subject that is no session) is not
/// guessed moot.
fn moot(alert: &Alert, agents: Option<&[Agent]>) -> bool {
    alert.kind == "agent_stuck" && agent(alert, agents).is_some_and(|agent| !agent.live)
}

/// A stuck alert whose live session was judged after it fired, by a
/// judgement with no `stuck` score: nothing has scored it since. Its
/// session's agent, or none when it is not stale.
fn stale<'a>(alert: &Alert, agents: Option<&'a [Agent]>) -> Option<&'a Agent> {
    if alert.kind != "agent_stuck" {
        return None;
    }
    let agent = agent(alert, agents)?;
    let judged = agent.judged_at_ms?;
    let unscored = agent
        .judgement
        .as_ref()
        .is_some_and(|judgement| judgement.stuck.is_none());
    (agent.live && judged > alert.fired_at_ms && unscored).then_some(agent)
}

/// An owner landing's `validator_defect` alerts from before objective 056
/// (evidence `owner: true` and a numeric `mission`, no `source`), grouped
/// by landing and scenario: the first of each group of two or more maps to
/// the missions it names together (`mission #4, mission #7`), every other
/// to none (said by the first). Other alerts are not in the map.
fn folded(alerts: &[&Alert]) -> Vec<(String, Option<String>)> {
    let mut groups: Vec<(String, Vec<(&Alert, f64)>)> = Vec::new();
    for alert in alerts
        .iter()
        .copied()
        .filter(|alert| alert.kind == "validator_defect")
    {
        let Some(evidence) = alert.evidence.as_object() else {
            continue;
        };
        let mission = evidence.get("mission").and_then(Value::as_f64);
        let owner = evidence.get("owner") == Some(&Value::Bool(true));
        let (true, Some(mission), false) = (owner, mission, evidence.contains_key("source")) else {
            continue;
        };
        let group = format!(
            "{}\u{0}{}",
            js_string(evidence.get("event_id")),
            js_string(evidence.get("scenario"))
        );
        match groups.iter_mut().find(|(key, _)| *key == group) {
            Some((_, members)) => members.push((alert, mission)),
            None => groups.push((group, vec![(alert, mission)])),
        }
    }
    let mut map = Vec::new();
    for (_, members) in groups.iter().filter(|(_, members)| members.len() >= 2) {
        let mut missions: Vec<f64> = members.iter().map(|(_, mission)| *mission).collect();
        missions.sort_by(f64::total_cmp);
        let named = missions
            .iter()
            .map(|mission| format!("mission #{}", js_num(*mission)))
            .collect::<Vec<_>>()
            .join(", ");
        for (index, (alert, _)) in members.iter().enumerate() {
            map.push((alert.key.clone(), (index == 0).then(|| named.clone())));
        }
    }
    map
}

/// An alert's words as of `now`: a `mission_idle` alert with a numeric
/// `evidence.since_ms` says how long as of now (objective 071); any other
/// keeps its text.
fn words(alert: &Alert, now: f64, locale: Locale) -> String {
    let since = alert
        .evidence
        .as_object()
        .and_then(|evidence| num(evidence.get("since_ms")));
    match since {
        Some(since) if alert.kind == "mission_idle" => {
            idle_words(&alert.subject, now - since, locale)
        }
        _ => alert.text.clone(),
    }
}

/// A stale stuck alert's words: when it was scored, and that its latest
/// judgement has no score.
fn stale_words(alert: &Alert, agent: &Agent, now: f64, locale: Locale) -> String {
    let score = alert
        .evidence
        .as_object()
        .and_then(|evidence| num(evidence.get("stuck")))
        .map_or_else(String::new, |score| format!(" {}", to_fixed(score, 2)));
    let fired = age_text(now - alert.fired_at_ms, locale);
    let judged = age_text(now - agent.judged_at_ms.unwrap_or(now), locale);
    let reason = agent
        .judgement
        .as_ref()
        .and_then(|judgement| judgement.reason.as_deref());
    match locale {
        Locale::Zh => {
            let reason = reason.map_or_else(String::new, |reason| format!("：{reason}"));
            format!("{fired}前卡住评分{score}；最近评审（{judged}前）未返回评分{reason}")
        }
        Locale::En => {
            let reason = reason.map_or_else(String::new, |reason| format!(": {reason}"));
            format!(
                "scored stuck{score} {fired} ago; not scored since (its latest judgement, {judged} ago, has no score{reason})"
            )
        }
    }
}

/// The items of the open alerts that still apply, in their order.
pub(super) fn needs(
    alerts: &[Alert],
    agents: Option<&[Agent]>,
    halted: &[f64],
    now: f64,
    locale: Locale,
) -> Vec<Need> {
    let live: Vec<&Alert> = alerts
        .iter()
        .filter(|alert| alert.open && !moot(alert, agents))
        .collect();
    let folds = folded(&live);
    let mut items = Vec::new();
    for alert in live {
        // A halted mission is said once, with its command.
        if alert.kind == "mission_halted"
            && halted
                .iter()
                .any(|id| alert.subject == format!("mission #{}", js_num(*id)))
        {
            continue;
        }
        let fold = folds
            .iter()
            .rev()
            .find(|(key, _)| *key == alert.key)
            .map(|(_, named)| named.as_ref());
        // Said by the first of its group.
        if fold == Some(None) {
            continue;
        }
        let evidence = alert.evidence.as_object();
        let unread = alert.kind == "message_not_taken"
            && fold.is_none()
            && evidence
                .and_then(|evidence| evidence.get("read_since_typed"))
                .and_then(Value::as_f64)
                .is_some_and(|read| read == 0.0);
        let field = if alert.kind == "owner_request_waiting" {
            "withdraw"
        } else {
            "command"
        };
        let stale = stale(alert, agents);
        let session = agent(alert, agents).map(|_| alert.subject.clone());
        items.push(Need {
            key: format!("alert:{}", alert.key),
            tone: if stale.is_some() {
                Tone::Know
            } else {
                Tone::Act
            },
            source: Source::Alert {
                kind: alert.kind.clone(),
                subject: fold
                    .flatten()
                    .map_or_else(|| alert.subject.clone(), Clone::clone),
                // A folded item stands for several alerts: no one key.
                judge: fold.is_none().then(|| judge_command(&alert.key)),
            },
            title: alert_title(&alert.kind, unread, locale),
            detail: Some(match stale {
                Some(agent) => stale_words(alert, agent, now, locale),
                None => words(alert, now, locale),
            }),
            full: None,
            since_ms: Some(alert.fired_at_ms),
            command: evidence
                .and_then(|evidence| evidence.get(field))
                .and_then(Value::as_str)
                .map(str::to_string),
            // A session's alert opens that agent's page.
            session,
        });
    }
    items
}
