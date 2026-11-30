//! The action list's words, in English and Chinese, as the page said them
//! (web/src/home.ts before issue #338): ages, sizes, an escalation's one
//! line, a halt's line and every alert kind's title.

use super::js::to_fixed;

/// The answer's language: `?locale=zh`, else English.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Locale {
    En,
    Zh,
}

/// A halted mission's line names at most this many gone scenarios.
pub(super) const GONE_SHOWN: usize = 5;

/// `x` rounded as `Math.round` does (half up).
fn round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// "5 h", "52 min": an age in the words a line can hold.
pub(super) fn age_text(ms: f64, locale: Locale) -> String {
    let minutes = round(ms / 60_000.0).max(0.0);
    let (count, en, zh) = if minutes < 60.0 {
        (minutes, "min", "分钟")
    } else {
        let hours = round(minutes / 60.0);
        if hours < 48.0 {
            (hours, "h", "小时")
        } else {
            (round(hours / 24.0), "d", "天")
        }
    };
    let count = super::js::js_num(count);
    match locale {
        Locale::En => format!("{count} {en}"),
        Locale::Zh => format!("{count} {zh}"),
    }
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Bytes in GiB, one decimal under 10 GiB.
pub(super) fn gib(bytes: f64) -> String {
    let digits = usize::from(bytes < 10.0 * GIB);
    format!("{} GiB", to_fixed(bytes / GIB, digits))
}

/// "1h00m" → "1h", "0h31m" → "31m".
fn short_duration(text: &str) -> String {
    let mut text = text.to_string();
    if let Some(head) = text.strip_suffix("00m")
        && let Some(hours) = head.strip_suffix('h')
        && hours
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_digit())
    {
        text.truncate(head.len());
    }
    if let Some(minutes) = text
        .strip_prefix("0h")
        .and_then(|rest| rest.strip_suffix('m'))
        && !minutes.is_empty()
        && minutes.bytes().all(|byte| byte.is_ascii_digit())
    {
        return format!("{minutes}m");
    }
    text
}

/// A run of JavaScript's `\S` from the start of `text`.
fn non_space(text: &str) -> &str {
    let end = text
        .char_indices()
        .find(|(_, c)| super::js::is_space(*c))
        .map_or(text.len(), |(at, _)| at);
    &text[..end]
}

/// The dispatcher's stall line, `task #<n>[ (mission #<m>)] has not moved
/// from step <step> for <waited> (bound <bound>)`, as its four parts (the
/// page's regular expression, read by hand).
fn stall(line: &str) -> Option<(&str, &str, &str, &str)> {
    let rest = line.strip_prefix("task #")?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let (task, mut rest) = rest.split_at(digits);
    if let Some(after) = rest.strip_prefix(" (mission #") {
        let mission = after.bytes().take_while(u8::is_ascii_digit).count();
        if mission > 0
            && let Some(after) = after[mission..].strip_prefix(')')
        {
            rest = after;
        }
    }
    let rest = rest.strip_prefix(" has not moved from step ")?;
    // `[\w ]+?`: the shortest run of word characters and spaces the rest
    // of the line follows.
    let run = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b' ')
        .count();
    (1..=run).find_map(|cut| {
        let (step, after) = rest.split_at(cut);
        let after = after.strip_prefix(" for ")?;
        let waited = non_space(after);
        if waited.is_empty() {
            return None;
        }
        let after = after[waited.len()..].strip_prefix(" (bound ")?;
        // `(\S+)\)`: the longest run of non-spaces that a `)` ends.
        let bound = non_space(after);
        let close = bound.rfind(')').filter(|at| *at > 0)?;
        Some((task, step, waited, &bound[..close]))
    })
}

/// An escalation's line in one line: a stall in words, else its first
/// clause (up to the first ": "), else the line.
pub(super) fn one_line(line: &str, locale: Locale) -> String {
    if let Some((task, step, waited, bound)) = stall(line) {
        let (waited, bound) = (short_duration(waited), short_duration(bound));
        return match locale {
            Locale::Zh => format!("T{task} 在 {step} 阶段等待 {waited}（上限 {bound}）"),
            Locale::En => format!("T{task} waiting for its {step} {waited} (bound {bound})"),
        };
    }
    match line.find(": ") {
        Some(clause) if clause > 0 && clause + 2 < line.len() => line[..clause].to_string(),
        _ => line.to_string(),
    }
}

/// An escalation's title from its `why`.
pub(super) fn escalation_title(why: &str, locale: Locale) -> String {
    if locale == Locale::Zh {
        let zh = match super::js::trim(why).to_lowercase().as_str() {
            "attention" => "需要人工关注",
            "stalled" => "执行停滞",
            "blocked" => "已阻塞",
            "conflict" => "存在冲突",
            "failed" => "执行失败",
            "waiting" => "等待响应",
            _ => return why.to_string(),
        };
        return zh.to_string();
    }
    let mut chars = why.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// A halt's line: the reason, then at most [`GONE_SHOWN`] gone scenarios
/// and "and N more"; `full` names them all when the line does not.
pub(super) fn halt_words(
    reason: &str,
    gone: Option<&[String]>,
    locale: Locale,
) -> (String, Option<String>) {
    let Some(gone) = gone.filter(|gone| !gone.is_empty()) else {
        return (reason.to_string(), None);
    };
    let shown = gone[..gone.len().min(GONE_SHOWN)].join(", ");
    let rest = gone.len().saturating_sub(GONE_SHOWN);
    let all = gone.join(", ");
    match locale {
        Locale::Zh => {
            let more = if rest > 0 {
                format!(" 等其余 {rest} 项")
            } else {
                String::new()
            };
            let full = (rest > 0).then(|| format!("{reason}；缺失场景：{all}"));
            (format!("{reason}；缺失场景：{shown}{more}"), full)
        }
        Locale::En => {
            let more = if rest > 0 {
                format!(" and {rest} more")
            } else {
                String::new()
            };
            let full = (rest > 0).then(|| format!("{reason}; gone: {all}"));
            (format!("{reason}; gone: {shown}{more}"), full)
        }
    }
}

/// Every alert kind's title, English then Chinese.
const ALERT_TITLES: [(&str, &str, &str); 18] = [
    ("agent_stuck", "An agent looks stuck", "Agent 疑似卡住"),
    (
        "judge_down",
        "The model judge answers no call",
        "模型评审无响应",
    ),
    ("integrator_down", "The integrator is down", "集成器离线"),
    (
        "controller_behind",
        "A landing waits for its deploy",
        "合入等待部署同步",
    ),
    ("deploy_failed", "A deploy failed", "部署失败"),
    ("mission_halted", "A mission is halted", "任务已阻断"),
    ("node_lost", "A node does not answer", "节点失联无响应"),
    (
        "task_undelivered",
        "A task was never delivered",
        "任务未成功下发",
    ),
    (
        "task_stalled",
        "A delivered task looks stalled",
        "已下发任务疑似停滞",
    ),
    (
        "admission_wait",
        "Work waits for room",
        "任务排队等待准入空间",
    ),
    ("backup_stale", "A backup is late", "备份已延迟"),
    (
        "source_away",
        "A mission's source is not a directory on this host",
        "任务源码目录在本机不可用",
    ),
    (
        "validator_defect",
        "A validator fails on main too",
        "main 分支验证器同样失败",
    ),
    (
        "task_parked",
        "A task is parked: load-sensitive twice",
        "任务因负载敏感两次被搁置",
    ),
    (
        "mission_idle",
        "A mission has no work",
        "任务线当前无待办作业",
    ),
    (
        "message_not_taken",
        "A message was not taken",
        "消息未被 Agent 接收",
    ),
    (
        "owner_request_waiting",
        "An owner's landing waits for its verdict",
        "Owner 合入请求等待裁决",
    ),
    (
        "guardrail_out_of_range",
        "A guardrail is out of its range",
        "护栏指标超出阈值",
    ),
];

/// A `message_not_taken` alert whose evidence says Spawn read no line of
/// the transcript since the message was typed (S17).
const UNREAD_TITLE: (&str, &str) = (
    "Spawn has read nothing of a transcript since a message was typed",
    "输入消息后尚未读取到会话日志",
);

/// An alert's title, without its subject: the page puts ` · ` and the
/// subject (an agent's name for a session) after it. `unread` is a
/// `message_not_taken` alert's `read_since_typed: 0`.
pub(super) fn alert_title(kind: &str, unread: bool, locale: Locale) -> String {
    let (en, zh) = if unread {
        UNREAD_TITLE
    } else {
        match ALERT_TITLES.iter().find(|(known, _, _)| *known == kind) {
            Some((_, en, zh)) => (*en, *zh),
            None => return kind.replace('_', " "),
        }
    };
    match locale {
        Locale::En => en.to_string(),
        Locale::Zh => zh.to_string(),
    }
}

/// `mission_idle`'s words as of now (objective 071).
pub(super) fn idle_words(subject: &str, idle_ms: f64, locale: Locale) -> String {
    let age = age_text(idle_ms, locale);
    match locale {
        Locale::Zh => format!("{subject} 距上个任务结束已空闲 {age}：其目标待办中暂无可分配任务"),
        Locale::En => format!(
            "{subject} has had no task in work for {age} since its last task ended: its objective backlog has nothing open to assign"
        ),
    }
}

/// How long a hold has left, in its title.
pub(super) fn hold_title(left_ms: Option<f64>, locale: Locale) -> String {
    let minutes = |left: f64| super::js::js_num((left / 60_000.0).ceil());
    match (locale, left_ms) {
        (Locale::En, None) => "Source held".to_string(),
        (Locale::En, Some(left)) if left <= 0.0 => "Source held, expired".to_string(),
        (Locale::En, Some(left)) => format!("Source held, expires in {} min", minutes(left)),
        (Locale::Zh, None) => "源码锁定".to_string(),
        (Locale::Zh, Some(left)) if left <= 0.0 => "源码锁定，已过期".to_string(),
        (Locale::Zh, Some(left)) => format!("源码锁定，{} 分钟后过期", minutes(left)),
    }
}
