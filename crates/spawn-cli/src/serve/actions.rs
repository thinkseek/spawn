//! `GET /api/actions[?locale=en|zh]` (issue #338): Home's one action list,
//! the owner's "Needs you" folded with the approvals queue, each thing said
//! once, with its counts. The page's `needsYou`, `actionableHomeNeeds`,
//! `mergeActions` and `actionCount` (web/src/home.ts and approvals.ts) were
//! this list; they are gone, and the sidebar badge, the Action Required
//! card and the Overview's status read this answer.
//!
//! It reads no table of its own. It is made of the answers of five boards
//! the page polls anyway, `/api/attention`, `/api/missions` (whole, or
//! `?summary=1`, whichever was read last), `/api/alerts?active=1`,
//! `/api/fleet` and `/api/approvals`, as [`answers::ANSWERS`] keeps them:
//! a request that accepts a shared answer (`Cache-Control: max-age=…`, as
//! the page sends) takes each board as it was last read up to
//! [`INPUT_AGE`] ago, so the control-plane host reads nothing more for it;
//! a board nobody read that recently, or a request that accepts no shared
//! answer (a script, `curl`), reads it now, and keeps it for the boards'
//! own polls. The page reads this answer again whenever one of those
//! boards' answers changes.
//!
//! The answer: `needs` (each `{key, tone: act|know, kind, title, subject,
//! detail, full, since_ms, command, resume, session, judge, behind}`, actions
//! first, oldest first within; an alert's `title` is its kind's, and the
//! page puts ` · ` and its `subject` after it, an agent's name when
//! `session` names one; `behind`, the ids of the prompts in the queue that
//! answer it, so it is not shown while one of them is), `approvals` (the
//! queue's items kept, as `/api/approvals` gave them), `counts` (`act`,
//! `know`: the badge and the card; `needs_act`, `outages`: the Overview's
//! status), `unread` (each board that could not be read, `{board, error}`)
//! and `generated_at_ms`, left out of the weak `ETag`.

mod alerts;
mod boards;
mod fold;
mod health;
mod js;
mod needs;
mod read;
mod words;

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tiny_http::{Method, Request};

use self::boards::{Alert, Approval, Fleet};
use self::needs::Boards;
use self::read::{Attention, Missions};
use self::words::Locale;
use super::Shared;
use super::answers::{self, Answer};

/// The route.
pub(super) const PATH: &str = "/api/actions";

/// How old a board's kept answer the list takes for a request that accepts
/// a shared one: longer than the page's slowest poll of the boards while
/// its stream is live (the missions summary, 15 s, stretched four times),
/// so the list never reads a board the page reads itself.
pub(super) const INPUT_AGE: Duration = Duration::from_secs(90);

/// The five boards as read, and the ones that could not be.
pub(super) struct Read {
    pub(super) attention: Option<Attention>,
    pub(super) missions: Option<Missions>,
    pub(super) alerts: Option<Vec<Alert>>,
    pub(super) fleet: Option<Fleet>,
    pub(super) approvals: Option<Vec<Approval>>,
    /// Each board not read: `{board, error}`.
    pub(super) unread: Vec<Value>,
}

impl Read {
    /// The boards from their answers' bodies (or why each was not read).
    pub(super) fn from_bodies(
        attention: Result<Value, String>,
        missions: Result<Value, String>,
        alerts: Result<Value, String>,
        fleet: Result<Value, String>,
        approvals: Result<Value, String>,
    ) -> Self {
        let mut unread = Vec::new();
        let mut take = |name: &str, body: Result<Value, String>| match body {
            Ok(value) => Some(value),
            Err(error) => {
                unread.push(json!({ "board": name, "error": error }));
                None
            }
        };
        let attention = take("attention", attention);
        let missions = take("missions", missions);
        let alerts = take("alerts", alerts);
        let fleet = take("fleet", fleet);
        let approvals = take("approvals", approvals);
        let attention = attention.map(|value| Attention::read(&value));
        if attention.as_ref().is_some_and(Option::is_none) {
            unread.push(
                json!({ "board": "attention", "error": "not a dispatcher view: no pending list" }),
            );
        }
        let approvals = approvals.map(|value| Approval::list(&value));
        if approvals.as_ref().is_some_and(Option::is_none) {
            unread.push(json!({ "board": "approvals", "error": "not a list of approvals" }));
        }
        Self {
            attention: attention.flatten(),
            missions: missions.map(|value| Missions::read(&value)),
            alerts: alerts.map(|value| Alert::list(&value)),
            fleet: fleet.map(|value| Fleet::read(&value)),
            approvals: approvals.flatten(),
            unread,
        }
    }
}

/// The answer from the boards as read, as of `now`.
pub(super) fn compose(read: &Read, now: f64, locale: Locale) -> Value {
    let boards = Boards {
        attention: read.attention.as_ref(),
        missions: read.missions.as_ref(),
        alerts: read.alerts.as_deref(),
        fleet: read.fleet.as_ref(),
    };
    let all = needs::needs_you(&boards, now, locale);
    let mut answer = fold::answer(&all, read.approvals.as_deref().unwrap_or_default());
    answer["generated_at_ms"] = js::number(now);
    answer["unread"] = json!(read.unread);
    answer
}

/// `?locale=`: `en` (the default) or `zh`.
fn locale(query: &str) -> Result<Locale, String> {
    match super::parameter(query, "locale") {
        None | Some("en") => Ok(Locale::En),
        Some("zh") => Ok(Locale::Zh),
        Some(other) => Err(format!(
            "{}bad locale {other}: en or zh",
            super::BAD_REQUEST
        )),
    }
}

/// A board's answer, shared ([`answers::ANSWERS`]): kept from at most
/// `accepted` ago, else read now and kept.
fn board(shared: &Shared, path: &str, query: &str, accepted: Duration) -> Arc<Answer> {
    answers::ANSWERS.get(&answers::key(path, query), accepted, || {
        super::with_shared_reader(
            shared,
            || match super::reader(path, query) {
                Some(read) => answers::answer(path, read(), super::BAD_REQUEST),
                None => Answer {
                    status: 500,
                    body: json!({ "error": format!("no read for {path}") }).to_string(),
                    etag: None,
                },
            },
            |answer| answer.status == 500,
            super::busy_answer,
        )
    })
}

/// An answer's JSON, or why there is none.
fn body(answer: &Answer) -> Result<Value, String> {
    let value: Value = serde_json::from_str(&answer.body).map_err(|error| error.to_string())?;
    if answer.status == 200 {
        return Ok(value);
    }
    let error = value["error"].as_str().unwrap_or("no answer");
    Err(format!("HTTP {}: {error}", answer.status))
}

/// The mission board: whichever of its two forms was read last, within
/// `accepted`, else its summary read now.
fn missions(shared: &Shared, accepted: Duration) -> Arc<Answer> {
    let kept = [("/api/missions", ""), ("/api/missions", "summary=1")]
        .iter()
        .filter_map(|(path, query)| answers::ANSWERS.kept(&answers::key(path, query), accepted))
        .max_by_key(|(at, _)| *at)
        .map(|(_, answer)| answer);
    kept.unwrap_or_else(|| board(shared, "/api/missions", "summary=1", accepted))
}

/// The five boards for a request that accepts answers `accepted` old.
fn read_boards(shared: &Shared, accepted: Duration) -> Read {
    let age = if accepted.is_zero() {
        Duration::ZERO
    } else {
        INPUT_AGE
    };
    Read::from_bodies(
        body(&board(shared, "/api/attention", "", age)),
        body(&missions(shared, age)),
        body(&board(shared, "/api/alerts", "active=1", age)),
        body(&board(shared, "/api/fleet", "", age)),
        body(&board(shared, "/api/approvals", "", age)),
    )
}

/// Answer `GET|HEAD /api/actions` (405 for any other method, 400 for a
/// locale other than `en` or `zh`), with its weak `ETag` and 304.
pub(super) fn respond(request: Request, query: &str, shared: &Shared) -> Result<(), String> {
    if !matches!(request.method(), Method::Get | Method::Head) {
        return request
            .respond(super::not_allowed("GET"))
            .map_err(|error| error.to_string());
    }
    let accepted = answers::accepted_age(super::header(&request, "Cache-Control"));
    let composed = locale(query).map(|locale| {
        let now = js::ms(super::now_ms());
        compose(&read_boards(shared, accepted), now, locale)
    });
    let answer = answers::answer(PATH, composed, super::BAD_REQUEST);
    let if_none_match = super::header(&request, "If-None-Match").map(str::to_string);
    answers::respond(request, &answer, if_none_match.as_deref())
}
