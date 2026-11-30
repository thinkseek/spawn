//! The dispatcher's view and the mission board as the page normalized
//! them (web/src/attention.ts `normalizeAttention`, missions.ts
//! `normalizeMissions`), cut to the fields the action list uses. A field
//! of the wrong type reads as the page read it: missing. The other boards
//! are [`super::boards`].

use std::cmp::Ordering;

use serde_json::{Map, Value};

use super::js::{collapse, line, list, num, opt_text, text, trim, trim_end, units};

/// `/api/attention`: the supervisor's question, the escalations, the holds
/// and the dispatcher's warnings.
pub(super) struct Attention {
    pub(super) question: Option<Question>,
    pub(super) pending: Vec<Escalation>,
    pub(super) told: Vec<Escalation>,
    pub(super) holds: Vec<Hold>,
    pub(super) warnings: Vec<String>,
}

/// The supervisor's open question to the owner.
pub(super) struct Question {
    pub(super) session: String,
    pub(super) reply: Option<String>,
    pub(super) human: Option<String>,
    pub(super) asked_at_ms: Option<f64>,
}

/// One escalation, pending or told.
pub(super) struct Escalation {
    pub(super) session_id: String,
    pub(super) agent_id: Option<String>,
    pub(super) why: String,
    pub(super) line: String,
    pub(super) tag: String,
    pub(super) since_ms: Option<f64>,
    pub(super) told_at_ms: Option<f64>,
}

/// The owner's hold on a source.
pub(super) struct Hold {
    pub(super) source: String,
    /// The hold's id, its event (`hold` in the board's answer).
    pub(super) id: f64,
    pub(super) reason: Option<String>,
    pub(super) held_at_ms: Option<f64>,
    pub(super) expires_ms: Option<f64>,
    pub(super) waiting: usize,
}

/// `/api/missions` (whole or `?summary=1`): the missions newest first, the
/// approved residents' ids and the holds.
pub(super) struct Missions {
    /// Every mission the board lists, the newest first.
    pub(super) newest_first: Vec<Mission>,
    pub(super) approved: Vec<[Option<String>; 2]>,
    pub(super) holds: Vec<Hold>,
}

pub(super) struct Mission {
    pub(super) id: Option<f64>,
    pub(super) name: String,
    pub(super) halted: Option<String>,
    pub(super) halt: Option<Halt>,
    pub(super) created_at_ms: Option<f64>,
    pub(super) updated_at_ms: Option<f64>,
}

/// A halt's `mission.halted` event, when, and the scenarios gone.
pub(super) struct Halt {
    pub(super) event: f64,
    pub(super) at_ms: Option<f64>,
    pub(super) gone: Option<Vec<String>>,
}

pub(super) fn owned(text: Option<&str>) -> Option<String> {
    text.map(str::to_string)
}

impl Attention {
    /// None when the answer is not the dispatcher's view (no `pending`
    /// list): the page's read failed then.
    pub(super) fn read(value: &Value) -> Option<Self> {
        let raw = value.as_object()?;
        if !raw.get("pending").is_some_and(Value::is_array) {
            return None;
        }
        let items = |entries: Option<&Value>, told: bool| -> Vec<Escalation> {
            list(entries)
                .iter()
                .filter_map(|entry| Escalation::read(entry, told))
                .collect()
        };
        let supervisor = raw.get("supervisor").and_then(Value::as_object);
        let question = supervisor.and_then(|supervisor| {
            let question = supervisor.get("question")?.as_object()?;
            let human = question.get("human").and_then(Value::as_object);
            Some(Question {
                session: text(supervisor.get("session_id"))
                    .unwrap_or("session_supervisor")
                    .to_string(),
                reply: owned(opt_text(question.get("text"))),
                human: owned(human.and_then(|human| opt_text(human.get("text")))),
                asked_at_ms: num(question.get("asked_at_ms")),
            })
        });
        Some(Self {
            question,
            pending: items(raw.get("pending"), false),
            told: items(raw.get("told"), true),
            holds: Hold::list(raw.get("holds")),
            warnings: list(raw.get("warnings"))
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
        })
    }
}

impl Escalation {
    fn read(value: &Value, told: bool) -> Option<Self> {
        let raw = value.as_object()?;
        let session_id = text(raw.get("session_id")).unwrap_or_default();
        let tag = text(raw.get("tag")).unwrap_or_default();
        if session_id.is_empty() && tag.is_empty() {
            return None;
        }
        Some(Self {
            session_id: session_id.to_string(),
            agent_id: owned(opt_text(raw.get("agent_id"))),
            why: text(raw.get("why")).unwrap_or("escalation").to_string(),
            line: text(raw.get("line")).unwrap_or_default().to_string(),
            tag: tag.to_string(),
            since_ms: num(raw.get("since_ms")),
            told_at_ms: if told {
                num(raw.get("told_at_ms"))
            } else {
                None
            },
        })
    }
}

impl Hold {
    /// The holds of a list; one without a source or a hold id is dropped.
    fn list(value: Option<&Value>) -> Vec<Self> {
        list(value)
            .iter()
            .filter_map(|entry| {
                let raw = entry.as_object()?;
                Some(Self {
                    source: opt_text(raw.get("source"))?.to_string(),
                    id: num(raw.get("hold"))?,
                    reason: owned(opt_text(raw.get("reason"))),
                    held_at_ms: num(raw.get("held_at_ms")),
                    expires_ms: num(raw.get("expires_ms")),
                    waiting: list(raw.get("waiting"))
                        .iter()
                        .filter(|task| num(Some(*task)).is_some())
                        .count(),
                })
            })
            .collect()
    }
}

impl Missions {
    pub(super) fn read(value: &Value) -> Self {
        let empty = Map::new();
        let raw = value.as_object().unwrap_or(&empty);
        let mut missions: Vec<Mission> = list(raw.get("missions"))
            .iter()
            .filter_map(Mission::read)
            .collect();
        // Newest first; missions without a time sink to the bottom.
        let order = |left: Option<f64>, right: Option<f64>| {
            right
                .unwrap_or(0.0)
                .partial_cmp(&left.unwrap_or(0.0))
                .unwrap_or(Ordering::Equal)
        };
        missions.sort_by(|left, right| {
            order(left.created_at_ms, right.created_at_ms).then_with(|| order(left.id, right.id))
        });
        let approved = list(raw.get("residents"))
            .iter()
            .filter_map(Value::as_object)
            .filter(|resident| {
                text(resident.get("state")).is_some_and(|state| state.to_lowercase() == "approved")
            })
            .map(|resident| {
                [
                    owned(opt_text(resident.get("session_id"))),
                    owned(opt_text(resident.get("agent_id"))),
                ]
            })
            .collect();
        Self {
            newest_first: missions,
            approved,
            holds: Hold::list(raw.get("holds")),
        }
    }
}

impl Mission {
    fn read(value: &Value) -> Option<Self> {
        let raw = value.as_object()?;
        let id = num(raw.get("id"));
        let halted = owned(opt_text(raw.get("halted")));
        let halt = halted
            .as_ref()
            .and_then(|_| raw.get("halt").and_then(Value::as_object))
            .and_then(|halt| {
                Some(Halt {
                    event: num(halt.get("event"))?,
                    at_ms: num(halt.get("at_ms")),
                    gone: halt.get("gone").and_then(Value::as_array).map(|gone| {
                        gone.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    }),
                })
            });
        let name = line(raw.get("mission_name"))
            .unwrap_or_else(|| fallback_name(opt_text(raw.get("text")), id));
        Some(Self {
            id,
            name,
            halted,
            halt,
            created_at_ms: num(raw.get("created_at_ms")),
            updated_at_ms: num(raw.get("updated_at_ms")),
        })
    }
}

/// A mission's name when the server names none (web/src/ordering.ts
/// `missionName`): its text up to a colon in its first 40 characters, else
/// its first sentence, cut at a word near 47 characters.
fn fallback_name(text: Option<&str>, id: Option<f64>) -> String {
    let text = collapse(trim(text.unwrap_or_default()));
    if text.is_empty() {
        return id.map_or_else(
            || "Mission".to_string(),
            |id| format!("Mission {}", super::js::js_num(id)),
        );
    }
    if let Some(colon) = text.find(':') {
        let at = units(&text[..colon]);
        if at > 0 && at <= 40 {
            return text[..colon].to_string();
        }
    }
    let sentence = text
        .char_indices()
        .find(|(at, c)| {
            super::js::is_space(*c)
                && text[..*at]
                    .chars()
                    .next_back()
                    .is_some_and(|last| matches!(last, '.' | '!' | '?'))
        })
        .map_or(text.as_str(), |(at, _)| &text[..at]);
    if units(sentence) <= 48 {
        return sentence
            .strip_suffix(['.', '!', '?'])
            .unwrap_or(sentence)
            .to_string();
    }
    let mut cut_at = 0;
    let mut count = 0;
    for c in sentence.chars() {
        count += c.len_utf16();
        if count > 47 {
            break;
        }
        cut_at += c.len_utf8();
    }
    let cut = &sentence[..cut_at];
    let shown = match cut.rfind(' ') {
        Some(space) if units(&cut[..space]) > 24 => &cut[..space],
        _ => cut,
    };
    format!("{}…", trim_end(shown))
}
