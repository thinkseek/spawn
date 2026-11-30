//! "Needs you": every item that needs the owner, actions first, oldest
//! first within (the page's `needsYou`, web/src/home.ts before issue #338).
//! Its sources: the supervisor's question, the pending and the told
//! escalations, halted missions, holds about to expire or holding work,
//! the open alerts ([`super::alerts`]), always-on agents not running, short
//! disks and memory, and the dispatcher's warnings.

use super::boards::{Alert, Fleet};
use super::read::{Attention, Escalation, Hold, Mission, Missions};
use super::words::{Locale, escalation_title, halt_words, hold_title, one_line};
use super::{alerts, health};

/// A held source asks for the owner this long before its hold expires.
pub(super) const HOLD_SOON_MS: f64 = 30.0 * 60_000.0;

/// `Act`: the owner has something to do; `Know`: worth knowing, nothing to
/// do yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tone {
    Act,
    Know,
}

/// A halted mission's resume from the page: the mission and the halt
/// (`mission.halted` event) it resumes.
#[derive(Clone, Copy, Debug)]
pub(super) struct Resume {
    pub(super) mission: f64,
    pub(super) halt: f64,
}

/// Where an item comes from, with what only that source carries.
#[derive(Clone, Debug)]
pub(super) enum Source {
    Question,
    Escalation,
    Halted {
        resume: Option<Resume>,
    },
    Hold,
    /// An open alert: its kind, its subject (a session the page names by
    /// its agent, a folded owner's validator item's missions, or as it is)
    /// and the verb that judges it (none for a folded item).
    Alert {
        kind: String,
        subject: String,
        judge: Option<String>,
    },
    Liveness,
    Disk,
    Memory,
    Warning,
}

/// One item of "Needs you".
#[derive(Clone, Debug)]
pub(super) struct Need {
    pub(super) key: String,
    pub(super) tone: Tone,
    pub(super) source: Source,
    pub(super) title: String,
    pub(super) detail: Option<String>,
    /// The whole text when `detail` shortens it.
    pub(super) full: Option<String>,
    pub(super) since_ms: Option<f64>,
    /// The command that acts on it, to copy.
    pub(super) command: Option<String>,
    /// The session whose page answers it.
    pub(super) session: Option<String>,
}

impl Need {
    pub(super) fn plain(key: String, tone: Tone, source: Source, title: String) -> Self {
        Self {
            key,
            tone,
            source,
            title,
            detail: None,
            full: None,
            since_ms: None,
            command: None,
            session: None,
        }
    }
}

/// What "Needs you" reads; `None` for a board not read.
pub(super) struct Boards<'a> {
    pub(super) attention: Option<&'a Attention>,
    pub(super) missions: Option<&'a Missions>,
    pub(super) alerts: Option<&'a [Alert]>,
    pub(super) fleet: Option<&'a Fleet>,
}

/// Every item that needs the owner, actions first, oldest first within.
pub(super) fn needs_you(boards: &Boards<'_>, now: f64, locale: Locale) -> Vec<Need> {
    let attention = boards.attention;
    let mut items: Vec<Need> = attention
        .and_then(|attention| question(attention, locale))
        .into_iter()
        .collect();
    if let Some(attention) = attention {
        items.extend(
            attention
                .pending
                .iter()
                .map(|item| escalation(item, false, locale)),
        );
        items.extend(
            attention
                .told
                .iter()
                .map(|item| escalation(item, true, locale)),
        );
    }
    let missions = boards
        .missions
        .map_or(&[][..], |missions| missions.newest_first.as_slice());
    let halted: Vec<f64> = missions
        .iter()
        .filter(|mission| mission.halted.is_some())
        .filter_map(|mission| mission.id)
        .collect();
    items.extend(
        missions
            .iter()
            .filter_map(|mission| halted_mission(mission, locale)),
    );
    let holds = boards
        .missions
        .map(|missions| &missions.holds)
        .or_else(|| attention.map(|attention| &attention.holds));
    items.extend(
        holds
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .filter_map(|hold| held(hold, now, locale)),
    );
    if let Some(alerts) = boards.alerts {
        let agents = boards.fleet.map(|fleet| fleet.agents.as_slice());
        items.extend(alerts::needs(alerts, agents, &halted, now, locale));
    }
    items.extend(health::needs(boards, locale));
    let warnings = attention.map_or(&[][..], |attention| attention.warnings.as_slice());
    let title = if locale == Locale::Zh {
        "调度器视图不完整"
    } else {
        "The dispatcher's view is incomplete"
    };
    items.extend(warnings.iter().enumerate().map(|(index, warning)| Need {
        detail: Some(warning.clone()),
        ..Need::plain(
            format!("warning:{index}"),
            Tone::Know,
            Source::Warning,
            title.into(),
        )
    }));
    let (act, know): (Vec<Need>, Vec<Need>) =
        items.into_iter().partition(|item| item.tone == Tone::Act);
    let mut ordered = oldest_first(act);
    ordered.extend(oldest_first(know));
    ordered
}

/// The supervisor's question to the owner: the owner's own words when it
/// quotes them, else its reply's last paragraph.
fn question(attention: &Attention, locale: Locale) -> Option<Need> {
    let question = attention.question.as_ref()?;
    let reply = question.reply.as_deref().map_or("", super::js::trim);
    let human = question.human.as_deref().map_or("", super::js::trim);
    let text = if human.is_empty() {
        last_paragraph(reply)
    } else {
        Some(human.to_string())
    };
    let title = if locale == Locale::Zh {
        "主控 Agent 向你提问"
    } else {
        "The supervisor asks you"
    };
    Some(Need {
        detail: text,
        since_ms: question.asked_at_ms,
        session: Some(question.session.clone()),
        ..Need::plain("question".into(), Tone::Act, Source::Question, title.into())
    })
}

/// A halted mission: its reason, its resume command, and its resume from
/// the page when its halt names its event.
fn halted_mission(mission: &Mission, locale: Locale) -> Option<Need> {
    let (Some(reason), Some(id)) = (mission.halted.as_deref(), mission.id) else {
        return None;
    };
    let halt = mission.halt.as_ref();
    let (detail, full) = halt_words(reason, halt.and_then(|halt| halt.gone.as_deref()), locale);
    let number = super::js::js_num(id);
    let title = if locale == Locale::Zh {
        format!("任务 #{number} {} 已阻断", mission.name)
    } else {
        format!("Mission #{number} {} is halted", mission.name)
    };
    let resume = halt.map(|halt| Resume {
        mission: id,
        halt: halt.event,
    });
    Some(Need {
        detail: Some(detail),
        full,
        since_ms: halt.and_then(|halt| halt.at_ms).or(mission.updated_at_ms),
        command: Some(format!("spawn mission resume --id {number}")),
        ..Need::plain(
            format!("halted:{number}"),
            Tone::Act,
            Source::Halted { resume },
            title,
        )
    })
}

/// The last paragraph of `text` (paragraphs part at a blank line).
fn last_paragraph(text: &str) -> Option<String> {
    let mut paragraphs = Vec::new();
    let mut start = 0;
    let mut at = 0;
    while let Some(offset) = text[at..].find('\n') {
        let newline = at + offset;
        let blank = text[newline + 1..].trim_start_matches([' ', '\t']);
        if blank.starts_with('\n') {
            paragraphs.push(&text[start..newline]);
            start = text.len() - blank.len() + 1;
            at = start;
        } else {
            at = newline + 1;
        }
    }
    paragraphs.push(&text[start..]);
    paragraphs
        .into_iter()
        .map(super::js::trim)
        .rfind(|paragraph| !paragraph.is_empty())
        .map(str::to_string)
}

fn escalation(item: &Escalation, told: bool, locale: Locale) -> Need {
    let zh = locale == Locale::Zh;
    let short = one_line(&item.line, locale);
    let full = match (told, zh) {
        (false, _) => item.line.clone(),
        (true, true) => format!("{}（已通知主控）", item.line),
        (true, false) => format!("{} (the supervisor was told)", item.line),
    };
    let detail = match (told, zh) {
        (false, _) => short.clone(),
        (true, true) => format!("{short} · 已通知主控"),
        (true, false) => format!("{short} · the supervisor was told"),
    };
    // Told items went to the supervisor and are unresolved: worth knowing;
    // an untold one is the owner's to look at now.
    let tone = if told { Tone::Know } else { Tone::Act };
    let key = format!("attention:{}:{}", item.tag, item.session_id);
    Need {
        detail: Some(detail),
        full: (full != short).then_some(full),
        since_ms: if told {
            item.told_at_ms.or(item.since_ms)
        } else {
            item.since_ms
        },
        session: item.agent_id.as_ref().map(|_| item.session_id.clone()),
        ..Need::plain(
            key,
            tone,
            Source::Escalation,
            escalation_title(&item.why, locale),
        )
    }
}

/// A held source, when its hold expires soon or a task waits on it.
fn held(hold: &Hold, now: f64, locale: Locale) -> Option<Need> {
    let left = hold.expires_ms.map(|expires| expires - now);
    let soon = left.is_some_and(|left| left <= HOLD_SOON_MS);
    if !soon && hold.waiting == 0 {
        return None;
    }
    let waiting = match (hold.waiting, locale) {
        (0, _) => String::new(),
        (count, Locale::Zh) => format!(" · {count} 个任务等待中"),
        (1, Locale::En) => " · 1 task waiting".to_string(),
        (count, Locale::En) => format!(" · {count} tasks waiting"),
    };
    let reason = hold
        .reason
        .as_ref()
        .map_or_else(String::new, |reason| format!(" · {reason}"));
    Some(Need {
        detail: Some(format!("{}{waiting}{reason}", hold.source)),
        since_ms: hold.held_at_ms,
        command: Some(format!("spawn mission release --source {}", hold.source)),
        ..Need::plain(
            format!("hold:{}", super::js::js_num(hold.id)),
            Tone::Act,
            Source::Hold,
            hold_title(left, locale),
        )
    })
}

/// Oldest first: the dated items take the dated places in order of time
/// (ties in their order), and an undated item keeps its place. Whenever
/// the page's comparator (dated by time, else by order) was consistent,
/// this is its order.
fn oldest_first(items: Vec<Need>) -> Vec<Need> {
    let mut dated: Vec<(f64, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(at, item)| item.since_ms.map(|since| (since, at)))
        .collect();
    let places: Vec<usize> = dated.iter().map(|(_, at)| *at).collect();
    dated.sort_by(|left, right| left.0.total_cmp(&right.0));
    let mut slots: Vec<Option<Need>> = items.into_iter().map(Some).collect();
    let mut order: Vec<usize> = (0..slots.len()).collect();
    for (place, (_, from)) in places.iter().zip(&dated) {
        order[*place] = *from;
    }
    order
        .into_iter()
        .filter_map(|from| slots[from].take())
        .collect()
}
