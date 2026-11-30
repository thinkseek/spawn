//! The host and the fleet in "Needs you": always-on agents not running
//! (web/src/ordering.ts `missingAlwaysOn`), disks under their warning and
//! memory under its warning. Each is worth knowing, with nothing to do.

use super::needs::{Boards, Need, Source, Tone};
use super::words::{Locale, gib};

/// Always-on agents not running, short disks and memory: worth knowing.
pub(super) fn needs(boards: &Boards<'_>, locale: Locale) -> Vec<Need> {
    let zh = locale == Locale::Zh;
    let mut items = Vec::new();
    let missing = missing_always_on(boards);
    if missing > 0 {
        let title = match (zh, missing) {
            (true, _) => format!("{missing} 个常驻 Agent 未运行"),
            (false, 1) => "1 always-on agent is not running".to_string(),
            (false, _) => format!("{missing} always-on agents are not running"),
        };
        let detail = if zh {
            "主控正在尝试重启；恢复前暂显示在此。"
        } else {
            "The supervisor restarts them; it is said here until they are back."
        };
        items.push(Need {
            detail: Some(detail.into()),
            ..Need::plain("liveness".into(), Tone::Know, Source::Liveness, title)
        });
    }
    let fleet = boards.fleet;
    for place in fleet.map_or(&[][..], |fleet| fleet.disk.as_slice()) {
        let Some(free) = place.free_bytes.filter(|free| *free < place.warn_bytes) else {
            continue;
        };
        let (free, warn, floor) = (gib(free), gib(place.warn_bytes), gib(place.floor_bytes));
        let label = &place.label;
        let (title, detail) = if zh {
            (
                format!("磁盘 {label}：剩余 {free}"),
                format!("低于告警阈值（{warn}）；低于 {floor} 将暂停新执行"),
            )
        } else {
            (
                format!("Disk {label}: {free} free"),
                format!("under its warning ({warn}); no execution starts under {floor}"),
            )
        };
        items.push(Need {
            detail: Some(detail),
            ..Need::plain(format!("disk:{label}"), Tone::Know, Source::Disk, title)
        });
    }
    let memory = fleet.and_then(|fleet| fleet.memory.as_ref());
    if let Some((available, warn)) = memory.and_then(|memory| {
        let available = memory
            .available_bytes
            .filter(|bytes| *bytes < memory.warn_bytes)?;
        Some((gib(available), gib(memory.warn_bytes)))
    }) {
        let (title, detail) = if zh {
            (
                format!("可用内存：{available}"),
                format!("低于告警阈值（{warn}）"),
            )
        } else {
            (
                format!("Memory: {available} available"),
                format!("under its warning ({warn})"),
            )
        };
        items.push(Need {
            detail: Some(detail),
            ..Need::plain("memory".into(), Tone::Know, Source::Memory, title)
        });
    }
    items
}

/// Always-on agents expected and not running (web/src/ordering.ts
/// `missingAlwaysOn`): the supervisor when no agent is one, and each
/// approved resident whose session and agent are both absent.
fn missing_always_on(boards: &Boards<'_>) -> usize {
    let agents = boards
        .fleet
        .map_or(&[][..], |fleet| fleet.agents.as_slice());
    let supervisor = usize::from(!agents.iter().any(|agent| agent.supervisor));
    let present = |id: &str| {
        agents
            .iter()
            .any(|agent| agent.session_id == id || agent.agent_id == id)
    };
    let residents = boards
        .missions
        .map_or(&[][..], |missions| missions.approved.as_slice());
    supervisor
        + residents
            .iter()
            .filter(|ids| !ids.iter().flatten().any(|id| present(id)))
            .count()
}
